//! What tells xdg-desktop-portal to use this backend.
//!
//! The XDG way: a `droidc.portal` file in `$XDG_DATA_HOME/xdg-desktop-portal/portals` says which
//! interfaces it has, and lines in the user's `portals.conf` prefer it (see [`install_backend`]). An
//! xdg-desktop-portal older than 1.20.1 gets a directory of its own (see [`install_legacy_dir`]).

use crate::error::{Error, Result};
use crate::host::Feature;
use crate::{xdg, BUS_NAME};
use std::path::{Path, PathBuf};

/// The backend's name for `portals.conf`: the `.portal` file's stem.
pub const PORTAL_NAME: &str = "droidc";
/// What `portals.conf` prefers for the FileChooser: droidc, then the usual desktop backends, for when
/// droidc's backend isn't running or the portal can't see it.
const PREFERENCE: &str = "droidc;gnome;kde;gtk;";
/// What `portals.conf` says for one of them then. GTK's backend comes after droidc's for an image that
/// gets it later, until the link starts again and takes the line out.
const FALLBACK_PREFERENCE: &str = "droidc;gtk;";

/// What this backend registers with xdg-desktop-portal.
#[derive(Debug, Clone, PartialEq)]
pub struct Registration {
    /// Everything it serves.
    features: Vec<Feature>,
    /// Of those that a desktop's own backend does better ([`Feature::is_fallback`]), the ones no other
    /// backend here has.
    fallbacks: Vec<Feature>,
}

impl Registration {
    /// For a backend with `features`, beside the backends whose `.portal` files are in `portal_dirs`.
    #[must_use]
    pub fn new(features: &[Feature], portal_dirs: &[PathBuf]) -> Registration {
        let theirs = others_interfaces(portal_dirs);
        let alone = |f: &Feature| !theirs.iter().any(|t| t == f.interface());
        Registration {
            features: features.to_vec(),
            fallbacks: features
                .iter()
                .copied()
                .filter(|f| f.is_fallback() && alone(f))
                .collect(),
        }
    }

    /// The `.portal` file that tells xdg-desktop-portal about the backend.
    fn portal_file(&self) -> String {
        let interfaces: Vec<&str> = self.features.iter().map(|f| f.interface()).collect();
        let interfaces = interfaces.join(";");
        format!("[portal]\nDBusName={BUS_NAME}\nInterfaces={interfaces};\n")
    }

    /// `portals.conf` with droidc for each interface it is to answer and the user chose nothing for.
    /// `None` when nothing changes. `legacy` is for an older portal (see [`install_legacy_dir`]).
    fn preferences(&self, conf: &str, legacy: bool) -> Option<String> {
        let mut changed: Option<String> = None;
        for feature in Feature::ALL {
            let conf = changed.as_deref().unwrap_or(conf);
            let key = feature.interface();
            let next = if feature.is_fallback() {
                fallback_preference(conf, key, self.fallbacks.contains(&feature))
            } else if self.features.contains(&feature) {
                key_preference(conf, key, legacy)
            } else {
                None
            };
            changed = next.or(changed);
        }
        changed
    }
}

/// The interfaces that backends other than droidc's have, by their `.portal` files in `portal_dirs`.
fn others_interfaces(portal_dirs: &[PathBuf]) -> Vec<String> {
    let ours = format!("{PORTAL_NAME}.portal");
    let mut found = Vec::new();
    for dir in portal_dirs {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = e.path();
            if path.extension().is_none_or(|x| x != "portal") || e.file_name() == *ours {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let groups = xdg::parse_groups(&text);
            let listed = groups.get("portal").and_then(|g| g.get("Interfaces"));
            found.extend(xdg::split_list(listed));
        }
    }
    found
}

/// Where xdg-desktop-portal finds `.portal` files, droidc's own among them.
pub fn portal_dirs() -> Vec<PathBuf> {
    xdg::data_dirs()
        .iter()
        .map(|d| d.join("xdg-desktop-portal/portals"))
        .collect()
}

/// `conf` with [`FALLBACK_PREFERENCE`] for `key` when droidc is to answer it, and without it otherwise.
/// Anything else the user has there stays.
fn fallback_preference(conf: &str, key: &str, wanted: bool) -> Option<String> {
    let line = format!("{key}={FALLBACK_PREFERENCE}");
    if wanted {
        return set_preference(conf, key, &line);
    }
    conf.lines().any(|l| l.trim() == line).then(|| {
        conf.lines()
            .filter(|l| l.trim() != line)
            .map(|l| format!("{l}\n"))
            .collect()
    })
}

fn key_preference(conf: &str, key: &str, legacy: bool) -> Option<String> {
    // Old frontends can choose any matching backend in a list, not necessarily the first.
    let preference = if legacy { "droidc;" } else { PREFERENCE };
    let generated = format!("{key}={PREFERENCE}");
    // Replace our generated default only in the legacy runtime copy.
    if legacy && conf.lines().any(|l| l.trim() == generated) {
        let lines = conf.lines().map(|l| {
            if l.trim() == generated {
                format!("{key}={preference}\n")
            } else {
                format!("{l}\n")
            }
        });
        return Some(lines.collect());
    }
    set_preference(conf, key, &format!("{key}={preference}"))
}

/// `conf` with `line` in its `[preferred]` section, unless that already has something for `key`.
fn set_preference(conf: &str, key: &str, line: &str) -> Option<String> {
    let mut lines: Vec<String> = conf.lines().map(str::to_string).collect();
    let mut section = String::new();
    let mut preferred_at = None;
    let mut preferred_end = lines.len();
    for (i, l) in lines.iter().enumerate() {
        let t = l.trim();
        if t.starts_with('[') {
            if section == "[preferred]" && preferred_end == lines.len() {
                preferred_end = i;
            }
            section = t.to_string();
            if t == "[preferred]" && preferred_at.is_none() {
                preferred_at = Some(i);
            }
            continue;
        }
        if section == "[preferred]" && t.split_once('=').is_some_and(|(k, _)| k.trim() == key) {
            return None;
        }
    }
    match preferred_at {
        Some(_) => {
            let mut at = preferred_end;
            while at > 0 && lines[at - 1].trim().is_empty() {
                at -= 1;
            }
            lines.insert(at, line.to_string());
        }
        None => {
            if lines.last().is_some_and(|l| !l.trim().is_empty()) {
                lines.push(String::new());
            }
            lines.push("[preferred]".into());
            lines.push(line.to_string());
        }
    }
    let mut text = lines.join("\n");
    text.push('\n');
    Some(text)
}

/// The user's `portals.conf` xdg-desktop-portal reads: the first `<desktop>-portals.conf` that exists
/// for the current desktops, else `portals.conf`.
pub fn config_file(config_dir: &Path, desktops: &str) -> PathBuf {
    let dir = config_dir.join("xdg-desktop-portal");
    desktops
        .split(':')
        .filter(|d| !d.is_empty())
        .map(|d| dir.join(format!("{}-portals.conf", d.to_ascii_lowercase())))
        .find(|p| p.exists())
        .unwrap_or_else(|| dir.join("portals.conf"))
}

fn write_if_changed(path: &Path, text: &str) -> Result<bool> {
    if std::fs::read_to_string(path).ok().as_deref() == Some(text) {
        return Ok(false);
    }
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| Error::storage(format!("{}: {e}", d.display())))?;
    }
    let tmp = path.with_extension("droidc-tmp");
    std::fs::write(&tmp, text)
        .and_then(|_| std::fs::rename(&tmp, path))
        .map_err(|e| Error::storage(format!("{}: {e}", path.display())))?;
    Ok(true)
}

/// Registers the backend with xdg-desktop-portal under `$XDG_DATA_HOME` and `$XDG_CONFIG_HOME`.
/// Returns true when a file changed, so a running portal has to be restarted to see it.
pub fn install_backend(
    data_dir: &Path,
    config_dir: &Path,
    desktops: &str,
    reg: &Registration,
) -> Result<bool> {
    let portal = data_dir
        .join("xdg-desktop-portal/portals")
        .join(format!("{PORTAL_NAME}.portal"));
    let mut changed = write_if_changed(&portal, &reg.portal_file())?;
    let conf = config_file(config_dir, desktops);
    let cur = std::fs::read_to_string(&conf).unwrap_or_default();
    if let Some(text) = reg.preferences(&cur, false) {
        changed |= write_if_changed(&conf, &text)?;
    }
    Ok(changed)
}

/// The first xdg-desktop-portal that reads `.portal` files from `$XDG_DATA_HOME` and `$XDG_DATA_DIRS`.
/// Older ones read them from `/usr/share` only, unless [`PORTAL_DIR_ENV`] points elsewhere.
pub const DATA_DIRS_SINCE: (u32, u32, u32) = (1, 20, 1);
/// Where an older xdg-desktop-portal reads its `.portal` files and its `portals.conf` from, in place of
/// every other directory.
pub const PORTAL_DIR_ENV: &str = "XDG_DESKTOP_PORTAL_DIR";
/// Where distributions install xdg-desktop-portal (Fedora and Debian, then Arch).
const PORTAL_BINARIES: &[&str] = &[
    "/usr/libexec/xdg-desktop-portal",
    "/usr/lib/xdg-desktop-portal",
    "/usr/lib/xdg-desktop-portal/xdg-desktop-portal",
];
/// The directory built for an older portal, under `$XDG_RUNTIME_DIR`.
const LEGACY_DIR: &str = "droidc/xdg-desktop-portal";
/// The drop-ins that point the portal at it, in a session and outside one (see `portal_start.rs`), under
/// `$XDG_RUNTIME_DIR` (a user unit directory).
const LEGACY_DROPINS: [&str; 2] = [
    "systemd/user/xdg-desktop-portal.service.d/50-droidc.conf",
    "systemd/user/droidc-outside-session-xdg-desktop-portal.service.d/50-droidc.conf",
];

/// The version in `xdg-desktop-portal --version`'s output (`xdg-desktop-portal 1.18.4`).
pub fn parse_version(out: &str) -> Option<(u32, u32, u32)> {
    let v = out
        .split_whitespace()
        .find(|w| w.starts_with(|c: char| c.is_ascii_digit()))?;
    let mut parts = v.split('.').map(|p| {
        p.chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse::<u32>()
    });
    let major = parts.next()?.ok()?;
    let minor = parts.next().and_then(|p| p.ok()).unwrap_or(0);
    let micro = parts.next().and_then(|p| p.ok()).unwrap_or(0);
    Some((major, minor, micro))
}

/// The installed xdg-desktop-portal's version, or `None` when it isn't installed or doesn't say.
pub fn installed_version() -> Option<(u32, u32, u32)> {
    let bin = PORTAL_BINARIES
        .iter()
        .map(Path::new)
        .find(|p| p.is_file())?;
    let out = std::process::Command::new(bin)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    parse_version(&String::from_utf8_lossy(&out.stdout))
}

/// Whether a portal of this version needs [`install_legacy_dir`] to find the droidc backend.
pub fn needs_legacy_dir(version: Option<(u32, u32, u32)>) -> bool {
    version.is_some_and(|v| v < DATA_DIRS_SINCE)
}

/// The directories xdg-desktop-portal 1.18 searches for `portals.conf`, in its order: the user's
/// config, `$XDG_CONFIG_DIRS`, `/etc`, the user's data, `$XDG_DATA_DIRS` and `/usr/share`.
pub fn config_search_dirs(data_home: &Path, config_home: &Path) -> Vec<PathBuf> {
    let list = |var: &str, dflt: &str| -> Vec<PathBuf> {
        let v = std::env::var(var).ok().filter(|v| !v.is_empty());
        v.as_deref()
            .unwrap_or(dflt)
            .split(':')
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
            .collect()
    };
    let sub = |d: &Path| d.join("xdg-desktop-portal");
    let mut dirs = vec![sub(config_home)];
    dirs.extend(list("XDG_CONFIG_DIRS", "/etc/xdg").iter().map(|d| sub(d)));
    dirs.push("/etc/xdg-desktop-portal".into());
    dirs.push(sub(data_home));
    dirs.extend(
        list("XDG_DATA_DIRS", "/usr/local/share:/usr/share")
            .iter()
            .map(|d| sub(d)),
    );
    dirs.push("/usr/share/xdg-desktop-portal".into());
    dirs
}

/// The `portals.conf` an older portal would read: in the first of `dirs` that has one, the first
/// `<desktop>-portals.conf` for the current desktops, else `portals.conf`.
pub fn effective_config(dirs: &[PathBuf], desktops: &str) -> Option<PathBuf> {
    let desktops: Vec<String> = desktops
        .split(':')
        .filter(|d| !d.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    dirs.iter().find_map(|dir| {
        desktops
            .iter()
            .map(|d| dir.join(format!("{d}-portals.conf")))
            .chain(std::iter::once(dir.join("portals.conf")))
            .find(|p| p.is_file())
    })
}

fn storage(path: &Path) -> impl Fn(std::io::Error) -> Error + '_ {
    move |e| Error::storage(format!("{}: {e}", path.display()))
}

/// Points `link` at `target`, unless it already does. Returns whether it changed.
fn link_if_changed(target: &Path, link: &Path) -> Result<bool> {
    if std::fs::read_link(link).ok().as_deref() == Some(target) {
        return Ok(false);
    }
    match std::fs::remove_file(link) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(storage(link)(e)),
        _ => {}
    }
    std::os::unix::fs::symlink(target, link).map_err(storage(link))?;
    Ok(true)
}

/// Gives an xdg-desktop-portal older than 1.20.1 ([`needs_legacy_dir`]) a directory of its own, since
/// it reads `.portal` files only from `/usr/share` and would never see droidc's.
///
/// The directory is `$XDG_RUNTIME_DIR/droidc/xdg-desktop-portal`: every `.portal` file in
/// `system_portals`, linked, droidc's, and the `portals.conf` the portal would have read
/// ([`effective_config`] over `config_dirs`) with droidc preferred for the FileChooser. A drop-in in
/// `$XDG_RUNTIME_DIR/systemd/user` sets [`PORTAL_DIR_ENV`] for the portal's unit. Both are rebuilt each
/// time, so a change to the image's portals or the user's config shows after the next start. When
/// `needed` is false, both are removed. Returns whether anything changed, so the unit has to be reloaded
/// and restarted.
pub fn install_legacy_dir(
    runtime: &Path,
    config_dirs: &[PathBuf],
    system_portals: &Path,
    desktops: &str,
    reg: &Registration,
    needed: bool,
) -> Result<bool> {
    let dir = runtime.join(LEGACY_DIR);
    let dropins = LEGACY_DROPINS.map(|d| runtime.join(d));
    if !needed {
        let mut had = false;
        for dropin in dropins.iter().filter(|d| d.exists()) {
            std::fs::remove_file(dropin).map_err(storage(dropin))?;
            had = true;
        }
        let _ = std::fs::remove_dir_all(&dir);
        return Ok(had);
    }
    std::fs::create_dir_all(&dir).map_err(storage(&dir))?;
    let ours = format!("{PORTAL_NAME}.portal");
    let mut want: Vec<String> = vec![ours.clone(), "portals.conf".into()];
    let mut changed = write_if_changed(&dir.join(&ours), &reg.portal_file())?;
    if let Ok(entries) = std::fs::read_dir(system_portals) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".portal") || name == ours {
                continue;
            }
            changed |= link_if_changed(&e.path(), &dir.join(&name))?;
            want.push(name);
        }
    }
    let conf = effective_config(config_dirs, desktops)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();
    let conf = reg.preferences(&conf, true).unwrap_or(conf);
    changed |= write_if_changed(&dir.join("portals.conf"), &conf)?;
    // What the image no longer ships, and anything else in the directory, goes.
    for e in std::fs::read_dir(&dir).map_err(storage(&dir))?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !want.contains(&name) {
            let _ = std::fs::remove_file(e.path());
            changed = true;
        }
    }
    let unit = format!(
        "[Service]\nEnvironment=\"{PORTAL_DIR_ENV}={}\"\n",
        dir.display()
    );
    for dropin in &dropins {
        changed |= write_if_changed(dropin, &unit)?;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// For a host that answers no questions, beside a desktop's backend that has everything.
    fn reg() -> Registration {
        let mut reg = Registration::new(&Feature::ALL[..7], &[]);
        reg.fallbacks.clear();
        reg
    }

    fn add_preference(conf: &str) -> Option<String> {
        reg().preferences(conf, false)
    }

    #[test]
    fn the_preference_is_added_once_and_the_users_choice_stays() {
        let t = add_preference("").unwrap();
        assert_eq!(
            t,
            "[preferred]\norg.freedesktop.impl.portal.FileChooser=droidc;gnome;kde;gtk;\n\
             org.freedesktop.impl.portal.Wallpaper=droidc;gnome;kde;gtk;\n\
             org.freedesktop.impl.portal.Print=droidc;gnome;kde;gtk;\n\
             org.freedesktop.impl.portal.Notification=droidc;gnome;kde;gtk;\n"
        );
        assert!(add_preference(&t).is_none());

        let mine =
            "[preferred]\ndefault=gnome;gtk;\norg.freedesktop.impl.portal.FileChooser=kde;\n";
        // Their FileChooser stays; the Wallpaper, which they chose nothing for, is added.
        let t = add_preference(mine).unwrap();
        assert!(t.contains("FileChooser=kde;\n"), "{t}");
        assert!(t.contains("Wallpaper=droidc;"), "{t}");
        assert!(add_preference(&t).is_none());

        let other = "[preferred]\ndefault=gnome;\n\n[other]\nx=y\n";
        let t = add_preference(other).unwrap();
        let ours = t.find("FileChooser=droidc").unwrap();
        assert!(ours < t.find("[other]").unwrap(), "{t}");
        assert!(t.contains("default=gnome;"));
    }

    #[test]
    fn droidc_asks_where_no_desktops_backend_does() {
        let tmp = tempfile::tempdir().unwrap();
        let portals = tmp.path().join("portals");
        std::fs::create_dir_all(&portals).unwrap();
        let dirs = [portals.clone(), tmp.path().join("none")];
        let asked = Feature::ALL;
        let fallbacks =
            |q: &[Feature], dirs: &[PathBuf]| Registration::new(q, dirs).fallbacks.to_vec();
        // The host doesn't know the questions: they aren't served at all.
        let old = Registration::new(&Feature::ALL[..7], &dirs);
        assert_eq!(
            old.fallbacks,
            [Feature::ScreenCast, Feature::Settings, Feature::Inhibit]
        );
        assert!(!old.portal_file().contains("Access"));
        let file = Registration::new(&asked, &dirs).portal_file();
        assert!(
            file.contains("org.freedesktop.impl.portal.Access;"),
            "{file}"
        );
        assert!(file.ends_with("org.freedesktop.impl.portal.AppChooser;\n"));

        // droidc's own file is no other backend, nor is one without the interface.
        std::fs::write(portals.join("droidc.portal"), &file).unwrap();
        std::fs::write(
            portals.join("wlr.portal"),
            "[portal]\nDBusName=x.y\nInterfaces=org.freedesktop.impl.portal.Screenshot;\
             org.freedesktop.impl.portal.ScreenCast;\n",
        )
        .unwrap();
        assert_eq!(
            fallbacks(&asked, &dirs),
            [
                Feature::Settings,
                Feature::Inhibit,
                Feature::Access,
                Feature::AppChooser
            ]
        );
        let alone = Registration::new(&asked, &dirs);
        let conf = alone.preferences("", false).unwrap();
        assert!(conf.contains("\norg.freedesktop.impl.portal.Access=droidc;gtk;\n"));
        assert!(conf.contains("\norg.freedesktop.impl.portal.AppChooser=droidc;gtk;\n"));
        assert!(!conf.contains("ScreenCast"));
        assert_eq!(alone.preferences(&conf, false), None);

        // The image gets a desktop's backend, which asks from then on.
        std::fs::write(
            portals.join("gtk.portal"),
            "[portal]\nDBusName=x.z\nInterfaces=org.freedesktop.impl.portal.Access;\
             org.freedesktop.impl.portal.Settings;org.freedesktop.impl.portal.Inhibit;\
             org.freedesktop.impl.portal.AppChooser\n",
        )
        .unwrap();
        let beside = Registration::new(&asked, &dirs);
        assert_eq!(beside.fallbacks, []);
        let back = beside.preferences(&conf, false).unwrap();
        assert!(!back.contains("Access") && !back.contains("AppChooser"));
        assert!(back.contains("FileChooser=droidc;"), "{back}");
        assert_eq!(beside.preferences(&back, false), None);
        // What the user wrote themselves stays.
        let mine = back + "org.freedesktop.impl.portal.Access=droidc;\n";
        assert_eq!(beside.preferences(&mine, false), None);
        assert!(!alone
            .preferences(&mine, false)
            .unwrap()
            .contains("Access=droidc;gtk;"));
    }

    #[test]
    fn the_backend_is_registered_in_xdg_dirs() {
        let tmp = std::env::temp_dir().join(format!("droidc-fc-{}", std::process::id()));
        let (data, config) = (tmp.join("data"), tmp.join("config"));
        assert!(install_backend(&data, &config, "GNOME", &reg()).unwrap());
        let portal =
            std::fs::read_to_string(data.join("xdg-desktop-portal/portals/droidc.portal")).unwrap();
        assert!(portal.contains("DBusName=org.freedesktop.impl.portal.desktop.droidc\n"));
        assert!(
            std::fs::read_to_string(config.join("xdg-desktop-portal/portals.conf"))
                .unwrap()
                .contains("FileChooser=droidc;")
        );
        assert!(
            !install_backend(&data, &config, "GNOME", &reg()).unwrap(),
            "nothing changes"
        );

        // A desktop's own file is the one read, so the line goes there.
        let gnome = config.join("xdg-desktop-portal/gnome-portals.conf");
        std::fs::write(&gnome, "[preferred]\ndefault=gnome;gtk;\n").unwrap();
        assert_eq!(config_file(&config, "ubuntu:GNOME"), gnome);
        assert!(install_backend(&data, &config, "ubuntu:GNOME", &reg()).unwrap());
        assert!(std::fs::read_to_string(&gnome)
            .unwrap()
            .contains("FileChooser=droidc;"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn portal_versions_are_read_and_compared() {
        assert_eq!(
            parse_version("xdg-desktop-portal 1.18.4\n"),
            Some((1, 18, 4))
        );
        assert_eq!(parse_version("xdg-desktop-portal 1.21"), Some((1, 21, 0)));
        assert_eq!(parse_version("xdg-desktop-portal 23.0"), Some((23, 0, 0)));
        assert_eq!(parse_version("nothing here"), None);
        assert!(needs_legacy_dir(Some((1, 18, 4))));
        assert!(needs_legacy_dir(Some((1, 20, 0))));
        assert!(!needs_legacy_dir(Some((1, 20, 1))));
        assert!(!needs_legacy_dir(None), "no portal, nothing to do");
    }

    #[test]
    fn an_old_portal_gets_a_directory_that_includes_droidc() {
        let tmp = std::env::temp_dir().join(format!("droidc-legacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let (runtime, system) = (tmp.join("run"), tmp.join("usr/portals"));
        let (user, vendor) = (tmp.join("config"), tmp.join("usr"));
        std::fs::create_dir_all(&system).unwrap();
        std::fs::create_dir_all(&vendor).unwrap();
        std::fs::write(system.join("gnome.portal"), "[portal]\n").unwrap();
        std::fs::write(system.join("README"), "not a portal").unwrap();
        std::fs::write(
            vendor.join("gnome-portals.conf"),
            "[preferred]\ndefault=gnome;gtk;\n",
        )
        .unwrap();
        let dirs = vec![user.clone(), vendor.clone()];

        assert!(install_legacy_dir(&runtime, &dirs, &system, "GNOME", &reg(), true).unwrap());
        let dir = runtime.join(LEGACY_DIR);
        assert_eq!(
            std::fs::read_link(dir.join("gnome.portal")).unwrap(),
            system.join("gnome.portal")
        );
        assert!(!dir.join("README").exists());
        assert!(std::fs::read_to_string(dir.join("droidc.portal"))
            .unwrap()
            .contains(BUS_NAME));
        let conf = std::fs::read_to_string(dir.join("portals.conf")).unwrap();
        assert_eq!(
            conf,
            "[preferred]\ndefault=gnome;gtk;\norg.freedesktop.impl.portal.FileChooser=droidc;\n\
             org.freedesktop.impl.portal.Wallpaper=droidc;\n\
             org.freedesktop.impl.portal.Print=droidc;\n\
             org.freedesktop.impl.portal.Notification=droidc;\n"
        );
        for dropin in LEGACY_DROPINS {
            assert_eq!(
                std::fs::read_to_string(runtime.join(dropin)).unwrap(),
                format!(
                    "[Service]\nEnvironment=\"XDG_DESKTOP_PORTAL_DIR={}\"\n",
                    dir.display()
                )
            );
        }
        assert!(
            !install_legacy_dir(&runtime, &dirs, &system, "GNOME", &reg(), true).unwrap(),
            "nothing changes"
        );

        // The user's own file wins, and their FileChooser stays; a portal the image dropped goes.
        std::fs::create_dir_all(&user).unwrap();
        let generated = add_preference("").unwrap();
        std::fs::write(user.join("portals.conf"), &generated).unwrap();
        assert!(install_legacy_dir(&runtime, &dirs, &system, "GNOME", &reg(), true).unwrap());
        assert_eq!(
            std::fs::read_to_string(dir.join("portals.conf")).unwrap(),
            "[preferred]\norg.freedesktop.impl.portal.FileChooser=droidc;\n\
             org.freedesktop.impl.portal.Wallpaper=droidc;\n\
             org.freedesktop.impl.portal.Print=droidc;\n\
             org.freedesktop.impl.portal.Notification=droidc;\n"
        );
        assert_eq!(
            std::fs::read_to_string(user.join("portals.conf")).unwrap(),
            generated
        );
        std::fs::write(
            user.join("portals.conf"),
            "[preferred]\norg.freedesktop.impl.portal.FileChooser=gtk;\n",
        )
        .unwrap();
        std::fs::remove_file(system.join("gnome.portal")).unwrap();
        assert!(install_legacy_dir(&runtime, &dirs, &system, "GNOME", &reg(), true).unwrap());
        assert_eq!(
            std::fs::read_to_string(dir.join("portals.conf")).unwrap(),
            "[preferred]\norg.freedesktop.impl.portal.FileChooser=gtk;\n\
             org.freedesktop.impl.portal.Wallpaper=droidc;\n\
             org.freedesktop.impl.portal.Print=droidc;\n\
             org.freedesktop.impl.portal.Notification=droidc;\n"
        );
        assert!(std::fs::symlink_metadata(dir.join("gnome.portal")).is_err());

        // A newer portal: the drop-in and the directory go.
        assert!(install_legacy_dir(&runtime, &dirs, &system, "GNOME", &reg(), false).unwrap());
        assert!(!LEGACY_DROPINS.iter().any(|d| runtime.join(d).exists()) && !dir.exists());
        assert!(!install_legacy_dir(&runtime, &dirs, &system, "GNOME", &reg(), false).unwrap());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn the_config_search_follows_the_portal() {
        let dirs = config_search_dirs(Path::new("/h/.local/share"), Path::new("/h/.config"));
        assert_eq!(dirs[0], Path::new("/h/.config/xdg-desktop-portal"));
        assert!(dirs.contains(&PathBuf::from("/etc/xdg-desktop-portal")));
        assert_eq!(
            dirs.last().unwrap(),
            Path::new("/usr/share/xdg-desktop-portal")
        );
        let etc = dirs
            .iter()
            .position(|d| d == Path::new("/etc/xdg-desktop-portal"));
        let data = dirs
            .iter()
            .position(|d| d == Path::new("/h/.local/share/xdg-desktop-portal"));
        assert!(etc < data);
    }
}
