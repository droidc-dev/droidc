//! Android's shared storage in the guest's file manager, from the host's `storage` line.
//!
//! The host (Selkie) binds Android's storage volumes into the guest when it starts the container (under
//! proot a bind is fixed for the life of the process tree), at paths the user can change in the app,
//! udisks' `/run/media/$USER/<label>` by default. Then it sends one `storage` line saying what it bound:
//! each volume's `label` and guest `path`, and which of Android's standard folders should be the guest's
//! XDG user dirs (`user_dirs`, keyed by the name in `user-dirs.dirs` without `XDG_` and `_DIR`:
//! `DOWNLOAD`, `DOCUMENTS`, `PICTURES`, `MUSIC`, `VIDEOS`, …). An empty line (no volumes, no dirs) means
//! the guest has no access, for example after the user revoked it.
//!
//! [`apply`] makes the guest follow it:
//!
//! - **XDG user dirs.** Each dir is written to `$XDG_CONFIG_HOME/user-dirs.dirs`, the file
//!   `xdg-user-dirs-update` writes and GLib, Qt and `xdg-user-dir` read, keeping its other lines as they
//!   are. The guest's own value is kept in `$XDG_STATE_HOME/droidc/storage.json` the first time droidc
//!   replaces it, and put back once the host stops sending that dir, unless something else changed the
//!   entry since droidc wrote it (then that change stands).
//! - **Bookmarks.** Each volume gets a line in `$XDG_CONFIG_HOME/gtk-3.0/bookmarks` (GTK 3 and 4 read
//!   it), so GNOME Files and the file chooser show it in their sidebars, as they would a drive. Only the
//!   lines droidc added are ever removed. A UDisks2 stand-in can replace these later.
//!
//! A path must be absolute, have no `.` or `..` parts and be a directory in the guest, and a dir name
//! must be one of [`USER_DIRS`]; anything else is skipped with a warning, so a host bug never points
//! `Downloads` somewhere odd. Files are written only when they change, each through a temporary file.
//!
//! Apps that read their user dirs before the line arrived keep the old ones until they restart: GLib
//! reads `user-dirs.dirs` once per process.

use crate::error::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The XDG user dirs a host may set, as `user-dirs.dirs` names them between `XDG_` and `_DIR`.
pub const USER_DIRS: [&str; 8] = [
    "DESKTOP",
    "DOWNLOAD",
    "TEMPLATES",
    "PUBLICSHARE",
    "DOCUMENTS",
    "MUSIC",
    "PICTURES",
    "VIDEOS",
];

/// The state file, under `$XDG_STATE_HOME`.
pub const STATE_FILE: &str = "droidc/storage.json";

/// One Android storage volume the host bound into the guest.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Volume {
    /// What the user calls it ("Internal storage", an SD card's name).
    pub label: String,
    /// Where it is in the guest.
    pub path: String,
    /// Android's primary shared storage (`StorageVolume.isPrimary`).
    #[serde(default)]
    pub primary: bool,
    /// An SD card or USB drive.
    #[serde(default)]
    pub removable: bool,
}

/// The host's `storage` line.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Storage {
    #[serde(default)]
    pub volumes: Vec<Volume>,
    /// XDG user dir name (see [`USER_DIRS`]) to guest path.
    #[serde(default)]
    pub user_dirs: BTreeMap<String, String>,
}

/// Where the guest's files are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Files {
    /// `$XDG_CONFIG_HOME`.
    pub config: PathBuf,
    /// The state file ([`STATE_FILE`] under `$XDG_STATE_HOME`).
    pub state: PathBuf,
}

impl Files {
    /// From `HOME`, `XDG_CONFIG_HOME` and `XDG_STATE_HOME`; none without a home.
    pub fn from_env() -> Option<Files> {
        let home = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from);
        let dir = |var: &str, dflt: &str| {
            std::env::var_os(var)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .or_else(|| home.as_ref().map(|h| h.join(dflt)))
        };
        Some(Files {
            config: dir("XDG_CONFIG_HOME", ".config")?,
            state: dir("XDG_STATE_HOME", ".local/state")?.join(STATE_FILE),
        })
    }

    fn user_dirs(&self) -> PathBuf {
        self.config.join("user-dirs.dirs")
    }

    fn bookmarks(&self) -> PathBuf {
        self.config.join("gtk-3.0/bookmarks")
    }
}

/// What droidc remembers between lines and sessions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
struct Saved {
    /// For each dir droidc set, the guest's own value (as written in the file, quotes included), or
    /// none when the file had no entry.
    #[serde(default)]
    own: BTreeMap<String, Option<String>>,
    /// For each dir droidc set, the value it wrote.
    #[serde(default)]
    set: BTreeMap<String, String>,
    /// The bookmark lines droidc added.
    #[serde(default)]
    bookmarks: Vec<String>,
}

impl Saved {
    fn is_empty(&self) -> bool {
        self.own.is_empty() && self.set.is_empty() && self.bookmarks.is_empty()
    }
}

/// What [`apply`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Applied {
    /// User dirs written or put back.
    pub user_dirs: usize,
    /// Bookmarks added or removed.
    pub bookmarks: usize,
    /// Entries skipped, with why.
    pub warnings: Vec<String>,
}

/// A clean absolute path: no `.` or `..` parts, no empty name, no newline.
fn clean(path: &str) -> bool {
    !path.contains(['\n', '\r', '\0'])
        && path
            .strip_prefix('/')
            .is_some_and(|rest| !rest.split('/').any(|s| matches!(s, "" | "." | "..")))
}

/// A path as `xdg-user-dirs-update` writes it: in double quotes, with `"`, `\`, `$` and `` ` ``
/// escaped.
pub fn quote(path: &str) -> String {
    let mut s = String::with_capacity(path.len() + 2);
    s.push('"');
    for c in path.chars() {
        if matches!(c, '"' | '\\' | '$' | '`') {
            s.push('\\');
        }
        s.push(c);
    }
    s.push('"');
    s
}

/// A `file://` URI for `path`, as GTK writes bookmarks: every byte but unreserved ones and `/`
/// percent-encoded.
pub fn file_uri(path: &str) -> String {
    let mut s = String::from("file://");
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            s.push(char::from(b));
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

/// The `XDG_<NAME>_DIR=` key a `user-dirs.dirs` line sets, and its value as written.
fn entry(line: &str) -> Option<(&str, &str)> {
    let (k, v) = line.trim_start().split_once('=')?;
    let name = k.trim_end().strip_prefix("XDG_")?.strip_suffix("_DIR")?;
    (!name.is_empty() && !name.contains(char::is_whitespace)).then_some((name, v.trim()))
}

fn read(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).context(path.display().to_string()),
    }
}

/// Writes `contents` to `path` through a temporary file beside it, creating the directory.
fn write(path: &Path, contents: &str) -> Result<()> {
    let what = path.display();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).context(&what)?;
    }
    let tmp = path.with_extension("droidc-tmp");
    std::fs::write(&tmp, contents).context(&what)?;
    std::fs::rename(&tmp, path).context(&what)
}

/// `user-dirs.dirs` with `values` set (`Some`) or removed (`None`), its other lines kept. New
/// entries go at the end.
fn edit_user_dirs(old: Option<&str>, values: &BTreeMap<String, Option<String>>) -> String {
    let mut out = String::new();
    let mut done = std::collections::BTreeSet::new();
    match old {
        Some(text) => {
            for line in text.lines() {
                match entry(line).and_then(|(n, _)| values.get_key_value(n)) {
                    Some((name, v)) => {
                        if let (Some(v), true) = (v, done.insert(name.clone())) {
                            out.push_str(&format!("XDG_{name}_DIR={v}\n"));
                        }
                    }
                    None => {
                        out.push_str(line);
                        out.push('\n');
                    }
                }
            }
        }
        None => out.push_str(
            "# This file is written by xdg-user-dirs-update\n\
             # If you want to change or add directories, just edit the line you're\n\
             # interested in. All local changes will be retained on the next run.\n\
             # Format is XDG_xxx_DIR=\"$HOME/yyy\", where yyy is a shell-escaped\n\
             # homedir-relative path, or XDG_xxx_DIR=\"/yyy\", where /yyy is an\n\
             # absolute path. No other format is supported.\n#\n",
        ),
    }
    for (name, v) in values {
        if let (Some(v), false) = (v, done.contains(name)) {
            out.push_str(&format!("XDG_{name}_DIR={v}\n"));
        }
    }
    out
}

/// Makes the guest follow the host's `storage` line (see the module docs). `is_dir` says whether a
/// guest path is a directory (`Path::is_dir`, outside tests).
pub fn apply(files: &Files, line: &Storage, is_dir: &dyn Fn(&Path) -> bool) -> Result<Applied> {
    let mut applied = Applied::default();
    let mut saved: Saved = match read(&files.state)? {
        Some(s) => serde_json::from_str(&s).unwrap_or_else(|e| {
            applied
                .warnings
                .push(format!("{}: {e}; starting over", files.state.display()));
            Saved::default()
        }),
        None => Saved::default(),
    };
    let usable = |what: &str, path: &str, warnings: &mut Vec<String>| {
        let ok = clean(path) && is_dir(Path::new(path));
        if !ok {
            warnings.push(format!(
                "{what}: {path:?} is not a directory in the guest; skipped"
            ));
        }
        ok
    };

    // XDG user dirs.
    let mut wanted = BTreeMap::new();
    for (name, path) in &line.user_dirs {
        if !USER_DIRS.contains(&name.as_str()) {
            applied
                .warnings
                .push(format!("user dir {name:?} is not an XDG user dir; skipped"));
        } else if usable(name, path, &mut applied.warnings) {
            wanted.insert(name.clone(), quote(path));
        }
    }
    let dirs_path = files.user_dirs();
    let dirs_text = read(&dirs_path)?;
    let current: BTreeMap<&str, &str> = dirs_text
        .as_deref()
        .unwrap_or_default()
        .lines()
        .filter_map(entry)
        .collect();
    let mut changes: BTreeMap<String, Option<String>> = BTreeMap::new();
    for (name, value) in &wanted {
        let now = current.get(name.as_str()).copied();
        // Remember the guest's own value the first time, or again when something replaced ours.
        if saved.set.get(name).map(String::as_str) != now {
            saved.own.insert(name.clone(), now.map(String::from));
        }
        saved.set.insert(name.clone(), value.clone());
        if now != Some(value.as_str()) {
            changes.insert(name.clone(), Some(value.clone()));
        }
    }
    let dropped: Vec<String> = saved
        .set
        .keys()
        .filter(|n| !wanted.contains_key(*n))
        .cloned()
        .collect();
    for name in dropped {
        let ours = saved.set.remove(&name);
        let own = saved.own.remove(&name).flatten();
        // Put the guest's own value back, unless the entry changed since droidc wrote it.
        if ours.as_deref() == current.get(name.as_str()).copied() {
            changes.insert(name, own);
        }
    }
    if !changes.is_empty() {
        write(&dirs_path, &edit_user_dirs(dirs_text.as_deref(), &changes))?;
        applied.user_dirs = changes.len();
    }

    // Bookmarks.
    let mut marks: Vec<String> = Vec::new();
    for v in &line.volumes {
        if usable(&v.label, &v.path, &mut applied.warnings) {
            let label = v.label.replace(['\n', '\r'], " ");
            let label = label.trim();
            let m = if label.is_empty() {
                file_uri(&v.path)
            } else {
                format!("{} {label}", file_uri(&v.path))
            };
            if !marks.contains(&m) {
                marks.push(m);
            }
        }
    }
    let marks_path = files.bookmarks();
    let marks_text = read(&marks_path)?;
    let mut lines: Vec<String> = marks_text
        .as_deref()
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect();
    let before = lines.len();
    lines.retain(|l| !saved.bookmarks.contains(l) || marks.contains(l));
    let mut n = before - lines.len();
    for m in &marks {
        if !lines.contains(m) {
            lines.push(m.clone());
            n += 1;
        }
    }
    saved.bookmarks = marks;
    if n > 0 {
        let mut text = lines.join("\n");
        if !text.is_empty() {
            text.push('\n');
        }
        write(&marks_path, &text)?;
        applied.bookmarks = n;
    }

    // State.
    let old_state = read(&files.state)?;
    if saved.is_empty() {
        if old_state.is_some() {
            std::fs::remove_file(&files.state).context(files.state.display().to_string())?;
        }
    } else {
        let text = serde_json::to_string_pretty(&saved)
            .map_err(|e| crate::error::Error::internal(e.to_string()))?;
        if old_state.as_deref() != Some(text.as_str()) {
            write(&files.state, &text)?;
        }
    }
    Ok(applied)
}

#[cfg(test)]
mod tests {
    use super::*;

    const VOL: &str = "/run/media/root/Internal storage";

    fn files(dir: &Path) -> Files {
        Files {
            config: dir.join("config"),
            state: dir.join("state").join(STATE_FILE),
        }
    }

    fn line(dirs: &[(&str, &str)]) -> Storage {
        Storage {
            volumes: vec![Volume {
                label: "Internal storage".into(),
                path: VOL.into(),
                primary: true,
                removable: false,
            }],
            user_dirs: dirs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    fn all_dirs(_: &Path) -> bool {
        true
    }

    fn user_dirs(f: &Files) -> String {
        std::fs::read_to_string(f.user_dirs()).unwrap_or_default()
    }

    #[test]
    fn parses_the_hosts_line() {
        let m: crate::host_link::HostMsg = serde_json::from_str(
            r#"{"kind":"storage","volumes":[{"label":"SD card","path":"/run/media/root/SD card","removable":true}],
               "user_dirs":{"DOWNLOAD":"/run/media/root/Internal storage/Download"}}"#,
        )
        .unwrap();
        let crate::host_link::HostMsg::Storage(s) = m else {
            panic!("{m:?}")
        };
        assert!(s.volumes[0].removable && !s.volumes[0].primary);
        assert_eq!(s.user_dirs["DOWNLOAD"], format!("{VOL}/Download"));
        // No access: an empty line.
        let m: crate::host_link::HostMsg = serde_json::from_str(r#"{"kind":"storage"}"#).unwrap();
        assert_eq!(m, crate::host_link::HostMsg::Storage(Storage::default()));
    }

    #[test]
    fn sets_dirs_keeps_other_lines_and_puts_the_guests_own_back() {
        let d = tempfile::tempdir().unwrap();
        let f = files(d.path());
        std::fs::create_dir_all(&f.config).unwrap();
        std::fs::write(
            f.user_dirs(),
            "# mine\nXDG_DESKTOP_DIR=\"$HOME/Desktop\"\nXDG_DOWNLOAD_DIR=\"$HOME/Downloads\"\n",
        )
        .unwrap();
        let dl = format!("{VOL}/Download");
        let docs = format!("{VOL}/Documents");
        let a = apply(
            &f,
            &line(&[("DOWNLOAD", &dl), ("DOCUMENTS", &docs)]),
            &all_dirs,
        )
        .unwrap();
        assert_eq!(a.user_dirs, 2);
        assert!(a.warnings.is_empty(), "{:?}", a.warnings);
        let t = user_dirs(&f);
        assert!(
            t.starts_with("# mine\nXDG_DESKTOP_DIR=\"$HOME/Desktop\"\n"),
            "{t}"
        );
        assert!(t.contains(&format!("XDG_DOWNLOAD_DIR=\"{dl}\"\n")), "{t}");
        assert!(
            t.contains(&format!("XDG_DOCUMENTS_DIR=\"{docs}\"\n")),
            "{t}"
        );
        assert!(!t.contains("Downloads"), "{t}");

        // The same line again changes nothing.
        let a = apply(
            &f,
            &line(&[("DOWNLOAD", &dl), ("DOCUMENTS", &docs)]),
            &all_dirs,
        )
        .unwrap();
        assert_eq!((a.user_dirs, a.bookmarks), (0, 0));

        // Access revoked: Downloads comes back, Documents had no entry so it goes.
        let a = apply(&f, &Storage::default(), &all_dirs).unwrap();
        assert_eq!(a.user_dirs, 2);
        assert_eq!(
            user_dirs(&f),
            "# mine\nXDG_DESKTOP_DIR=\"$HOME/Desktop\"\nXDG_DOWNLOAD_DIR=\"$HOME/Downloads\"\n"
        );
        assert!(!f.state.exists(), "state left behind");
        assert_eq!(
            std::fs::read_to_string(f.bookmarks()).unwrap(),
            "",
            "bookmark left behind"
        );
    }

    #[test]
    fn writes_a_new_file_when_the_guest_has_none() {
        let d = tempfile::tempdir().unwrap();
        let f = files(d.path());
        let music = format!("{VOL}/Music");
        apply(&f, &line(&[("MUSIC", &music)]), &all_dirs).unwrap();
        let t = user_dirs(&f);
        assert!(
            t.starts_with("# This file is written by xdg-user-dirs-update"),
            "{t}"
        );
        assert!(t.ends_with(&format!("XDG_MUSIC_DIR=\"{music}\"\n")), "{t}");
    }

    #[test]
    fn a_change_made_after_droidc_stands() {
        let d = tempfile::tempdir().unwrap();
        let f = files(d.path());
        std::fs::create_dir_all(&f.config).unwrap();
        std::fs::write(f.user_dirs(), "XDG_DOWNLOAD_DIR=\"$HOME/Downloads\"\n").unwrap();
        let dl = format!("{VOL}/Download");
        apply(&f, &line(&[("DOWNLOAD", &dl)]), &all_dirs).unwrap();
        // The user points Downloads elsewhere by hand.
        std::fs::write(f.user_dirs(), "XDG_DOWNLOAD_DIR=\"/srv/dl\"\n").unwrap();
        let a = apply(&f, &Storage::default(), &all_dirs).unwrap();
        assert_eq!(a.user_dirs, 0);
        assert_eq!(user_dirs(&f), "XDG_DOWNLOAD_DIR=\"/srv/dl\"\n");
        assert!(!f.state.exists());
    }

    #[test]
    fn remembers_across_sessions() {
        let d = tempfile::tempdir().unwrap();
        let f = files(d.path());
        std::fs::create_dir_all(&f.config).unwrap();
        std::fs::write(f.user_dirs(), "XDG_PICTURES_DIR=\"$HOME/Pictures\"\n").unwrap();
        let pics = format!("{VOL}/Pictures");
        apply(&f, &line(&[("PICTURES", &pics)]), &all_dirs).unwrap();
        // A later session sends the same, then a session without access.
        apply(&f, &line(&[("PICTURES", &pics)]), &all_dirs).unwrap();
        apply(&f, &Storage::default(), &all_dirs).unwrap();
        assert_eq!(user_dirs(&f), "XDG_PICTURES_DIR=\"$HOME/Pictures\"\n");
    }

    #[test]
    fn skips_bad_names_and_paths() {
        let d = tempfile::tempdir().unwrap();
        let f = files(d.path());
        let ok = format!("{VOL}/Download");
        let s = line(&[
            ("DOWNLOAD", &ok),
            ("HOME", "/root"),
            ("MUSIC", "relative/Music"),
            ("VIDEOS", "/run/media/root/../../etc"),
            ("DOCUMENTS", "/missing"),
        ]);
        let a = apply(&f, &s, &|p: &Path| p != Path::new("/missing")).unwrap();
        assert_eq!(a.user_dirs, 1);
        assert_eq!(a.warnings.len(), 4, "{:?}", a.warnings);
        let t = user_dirs(&f);
        assert!(
            t.contains("XDG_DOWNLOAD_DIR") && !t.contains("XDG_MUSIC_DIR"),
            "{t}"
        );
        assert!(
            !t.contains("XDG_VIDEOS_DIR") && !t.contains("XDG_DOCUMENTS_DIR"),
            "{t}"
        );
    }

    #[test]
    fn bookmarks_each_volume_and_removes_only_its_own() {
        let d = tempfile::tempdir().unwrap();
        let f = files(d.path());
        std::fs::create_dir_all(f.bookmarks().parent().unwrap()).unwrap();
        std::fs::write(f.bookmarks(), "file:///root/src src\n").unwrap();
        let mut s = line(&[]);
        s.volumes.push(Volume {
            label: "SD card".into(),
            path: "/run/media/root/SD card".into(),
            primary: false,
            removable: true,
        });
        let a = apply(&f, &s, &all_dirs).unwrap();
        assert_eq!(a.bookmarks, 2);
        assert_eq!(
            std::fs::read_to_string(f.bookmarks()).unwrap(),
            "file:///root/src src\n\
             file:///run/media/root/Internal%20storage Internal storage\n\
             file:///run/media/root/SD%20card SD card\n"
        );
        // The SD card comes out.
        s.volumes.pop();
        assert_eq!(apply(&f, &s, &all_dirs).unwrap().bookmarks, 1);
        apply(&f, &Storage::default(), &all_dirs).unwrap();
        assert_eq!(
            std::fs::read_to_string(f.bookmarks()).unwrap(),
            "file:///root/src src\n"
        );
    }

    #[test]
    fn quoting_and_uris() {
        assert_eq!(quote("/a \"b\" $c `d` \\e"), r#""/a \"b\" \$c \`d\` \\e""#);
        assert_eq!(file_uri("/a b/ü#?"), "file:///a%20b/%C3%BC%23%3F");
        assert!(clean("/run/media/root/x"));
        for bad in ["/", "x", "/a/../b", "/a/./b", "/a//b", "/a\nb", ""] {
            assert!(!clean(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_broken_state_file_is_replaced() {
        let d = tempfile::tempdir().unwrap();
        let f = files(d.path());
        std::fs::create_dir_all(f.state.parent().unwrap()).unwrap();
        std::fs::write(&f.state, "{not json").unwrap();
        let a = apply(&f, &line(&[]), &all_dirs).unwrap();
        assert_eq!(a.warnings.len(), 1, "{:?}", a.warnings);
        assert!(std::fs::read_to_string(&f.state)
            .unwrap()
            .contains("Internal%20storage"));
    }
}
