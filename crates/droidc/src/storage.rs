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
//! **What is accepted.** The line is input from the Android app, so each path is checked before
//! droidc writes it anywhere ([`check`]), and anything else is skipped with a warning, so a host bug
//! never points `Downloads` somewhere odd:
//!
//! - every path is absolute, with no `.`, `..` or empty parts, no `:` (a proot or chroot bind can't
//!   name one) and no control characters;
//! - no path is at or under the guest's own system trees ([`SYSTEM`]), and no volume holds one (so
//!   `/run`, which holds `/run/droidc`, isn't a volume either);
//! - a volume is an existing directory, opened from `/` one component at a time with
//!   `O_PATH | O_DIRECTORY | O_NOFOLLOW`, each step checked with `fstat` ([`check`]): a symlink
//!   anywhere on it, even one that stays inside, is refused, so it can't lead out of where the host
//!   bound it;
//! - a user dir must be at or under one of the volumes accepted from the same line (by component, the
//!   host binds folders, not single paths, so a folder bound on its own is sent as a volume too), is
//!   opened the same way from that volume's descriptor, not looked up again by path, and its name must
//!   be one of [`USER_DIRS`].
//!
//! droidc never creates, removes or changes anything at those paths: it only writes the two files above
//! and its state file, each only when it changes and through a new temporary file beside it
//! (`O_EXCL | O_NOFOLLOW`, so a symlink left in its place isn't written through).
//!
//! **Trust.** Only the host writes host-link's stdin. Guest processes reach the link only through its
//! socket, which passes [`crate::host_link::CLIENT_KINDS`] out to the host and never takes a line for
//! this side, so nothing in the guest can send a `storage` line. The host is trusted to bind what it
//! says it bound; these checks keep a host bug from becoming a user dir or bookmark somewhere else.
//! What droidc writes is a path, which apps resolve again when they open it: a guest process (same
//! uid as host-link and those apps) can swap a checked folder for a symlink afterwards. That changes
//! what apps open later, which that process could do to them anyway; it gives it nothing it didn't
//! have, and doesn't change what droidc writes or where.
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

/// Guest trees no storage path may be at or under, and no volume may contain: the image's own system
/// and droidc's.
pub const SYSTEM: [&str; 13] = [
    "/bin",
    "/boot",
    "/dev",
    "/etc",
    "/lib",
    "/lib32",
    "/lib64",
    "/libx32",
    "/proc",
    "/run/droidc",
    "/sbin",
    "/sys",
    "/usr",
];

/// A clean absolute path: no `.` or `..` parts, no empty name, no control character.
fn clean(path: &str) -> bool {
    !path.contains(char::is_control)
        && path
            .strip_prefix('/')
            .is_some_and(|rest| !rest.split('/').any(|s| matches!(s, "" | "." | "..")))
}

/// Why `path` can't name a storage path: it isn't clean ([`clean`]) or has a `:`.
fn syntax(path: &str) -> std::result::Result<(), String> {
    if !clean(path) {
        return Err("is not a clean absolute path".into());
    }
    if path.contains(':') {
        return Err("has a ':', which a bind can't name".into());
    }
    Ok(())
}

/// The [`SYSTEM`] tree a clean `path` is at or under, or is above (as `/run` is above `/run/droidc`).
/// Compared by component, so `/usr2` is neither.
fn system_tree(path: &Path) -> Option<&'static str> {
    SYSTEM
        .iter()
        .find(|s| path.starts_with(s) || Path::new(s).starts_with(path))
        .copied()
}

/// Opens the directory `parts` names under `from` (which is at `at`), one component at a time with
/// `O_PATH | O_DIRECTORY | O_NOFOLLOW`, and checks each opened descriptor is a directory: a symlink
/// anywhere on the way, a missing part, or anything that isn't a directory is refused. Each step is
/// resolved against the descriptor of the one before, so nothing is looked up by path twice, and
/// `O_PATH` never opens the thing itself (a FIFO or device can't block or react).
fn descend(
    from: &rustix::fd::OwnedFd,
    at: &Path,
    parts: &[&str],
) -> std::result::Result<rustix::fd::OwnedFd, String> {
    use rustix::fs::{fstat, openat, statat, AtFlags, FileType, Mode, OFlags};
    let not_dir =
        |parent: &rustix::fd::OwnedFd, name: &str, at: &Path, e: Option<rustix::io::Errno>| {
            match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Symlink => {
                    format!("goes through a symlink at {:?}", at.display())
                }
                _ => match e {
                    Some(e) => format!("is not a directory ({:?}: {e})", at.display()),
                    None => format!("is not a directory ({:?})", at.display()),
                },
            }
        };
    let mut at = at.to_path_buf();
    let mut fd: Option<rustix::fd::OwnedFd> = None;
    for name in parts {
        let parent = fd.as_ref().unwrap_or(from);
        at.push(name);
        let next = match openat(
            parent,
            *name,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(next) => next,
            Err(rustix::io::Errno::NOENT) => {
                return Err(format!(
                    "is not in the guest ({:?} is missing)",
                    at.display()
                ))
            }
            Err(e) => return Err(not_dir(parent, name, &at, Some(e))),
        };
        // With O_PATH | O_NOFOLLOW the kernel may hand back the symlink itself: check what was opened.
        match fstat(&next) {
            Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Directory => {}
            Ok(_) => return Err(not_dir(parent, name, &at, None)),
            Err(e) => return Err(format!("can't be checked ({:?}: {e})", at.display())),
        }
        fd = Some(next);
    }
    match fd {
        Some(fd) => Ok(fd),
        None => from
            .try_clone()
            .map_err(|e| format!("can't be checked ({e})")),
    }
}

/// Why `path` can't be a storage path, or a descriptor (`O_PATH`) of the directory it is: clean
/// (`clean`), without a `:`, and an existing directory reached from `/` with no symlink anywhere on
/// it (`descend`).
pub fn check(path: &str) -> std::result::Result<rustix::fd::OwnedFd, String> {
    use rustix::fs::{open, Mode, OFlags};
    syntax(path)?;
    let root = open(
        "/",
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("can't be checked (/: {e})"))?;
    let parts: Vec<&str> = path[1..].split('/').collect();
    descend(&root, Path::new("/"), &parts)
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

/// Writes `contents` to `path` through a temporary file beside it, creating the directory. The
/// temporary file is made fresh (`O_CREAT | O_EXCL | O_NOFOLLOW`), so a leftover one, or a symlink
/// left in its place, is never written through.
fn write(path: &Path, contents: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let what = path.display();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).context(&what)?;
    }
    let tmp = path.with_extension("droidc-tmp");
    match std::fs::remove_file(&tmp) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(e).context(tmp.display().to_string())
        }
        _ => {}
    }
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)
        .context(&what)?;
    f.write_all(contents.as_bytes()).context(&what)?;
    drop(f);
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

/// The volumes of `line` that aren't at, under or above a [`SYSTEM`] tree and pass [`check`], with a
/// descriptor of each.
fn volumes<'a>(
    line: &'a Storage,
    warnings: &mut Vec<String>,
) -> Vec<(&'a Volume, rustix::fd::OwnedFd)> {
    let mut out = Vec::new();
    for v in &line.volumes {
        let why = syntax(&v.path)
            .and_then(|()| match system_tree(Path::new(&v.path)) {
                Some(s) => Err(format!("is or holds the guest's {s}")),
                None => Ok(()),
            })
            .and_then(|()| check(&v.path));
        match why {
            Ok(fd) => out.push((v, fd)),
            Err(why) => warnings.push(format!("volume {:?}: {:?} {why}; skipped", v.label, v.path)),
        }
    }
    out
}

/// Why user dir `path` can't be taken: it fails [`syntax`], is in a [`SYSTEM`] tree, isn't at or under
/// one of `volumes` (by component), or isn't a directory reached from that volume's descriptor without
/// a symlink ([`descend`]).
fn user_dir(
    path: &str,
    volumes: &[(&Volume, rustix::fd::OwnedFd)],
) -> std::result::Result<(), String> {
    syntax(path)?;
    let p = Path::new(path);
    if let Some(s) = system_tree(p) {
        return Err(format!("is in the guest's {s}"));
    }
    let Some((v, fd, rest)) = volumes.iter().find_map(|(v, fd)| {
        p.strip_prefix(&v.path)
            .ok()
            .map(|rest| (v, fd, rest.to_str().unwrap_or_default().to_string()))
    }) else {
        return Err("is in none of the volumes".into());
    };
    let parts: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
    descend(fd, Path::new(&v.path), &parts).map(drop)
}

/// Makes the guest follow the host's `storage` line (see the module docs).
pub fn apply(files: &Files, line: &Storage) -> Result<Applied> {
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
    let volumes = volumes(line, &mut applied.warnings);

    // XDG user dirs.
    let mut wanted = BTreeMap::new();
    for (name, path) in &line.user_dirs {
        if !USER_DIRS.contains(&name.as_str()) {
            applied
                .warnings
                .push(format!("user dir {name:?} is not an XDG user dir; skipped"));
            continue;
        }
        match user_dir(path, &volumes) {
            Ok(()) => {
                wanted.insert(name.clone(), quote(path));
            }
            Err(why) => applied
                .warnings
                .push(format!("user dir {name}: {path:?} {why}; skipped")),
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
    for (v, _) in &volumes {
        let label: String = v
            .label
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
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
    use std::os::unix::fs::symlink;

    /// A guest in a temporary directory: its config and state, and an "Internal storage" volume with
    /// Android's standard folders. Paths are canonical, as the guest would see them.
    struct Guest {
        _dir: tempfile::TempDir,
        root: PathBuf,
        files: Files,
        vol: String,
    }

    fn guest() -> Guest {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let vol = root.join("media/Internal storage");
        for d in ["Download", "Documents", "Music", "Pictures", "Movies"] {
            std::fs::create_dir_all(vol.join(d)).unwrap();
        }
        Guest {
            files: Files {
                config: root.join("config"),
                state: root.join("state").join(STATE_FILE),
            },
            vol: vol.display().to_string(),
            root,
            _dir: dir,
        }
    }

    impl Guest {
        fn at(&self, sub: &str) -> String {
            format!("{}/{sub}", self.vol)
        }

        fn line(&self, dirs: &[(&str, &str)]) -> Storage {
            Storage {
                volumes: vec![Volume {
                    label: "Internal storage".into(),
                    path: self.vol.clone(),
                    primary: true,
                    removable: false,
                }],
                user_dirs: dirs
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            }
        }

        fn user_dirs(&self) -> String {
            std::fs::read_to_string(self.files.user_dirs()).unwrap_or_default()
        }

        fn bookmarks(&self) -> String {
            std::fs::read_to_string(self.files.bookmarks()).unwrap_or_default()
        }

        /// Every file and directory under the guest, relative to it, sorted.
        fn tree(&self) -> Vec<String> {
            fn walk(base: &Path, at: &Path, out: &mut Vec<String>) {
                for e in std::fs::read_dir(at).unwrap() {
                    let p = e.unwrap().path();
                    out.push(p.strip_prefix(base).unwrap().display().to_string());
                    if p.is_dir() && !p.is_symlink() {
                        walk(base, &p, out);
                    }
                }
            }
            let mut out = Vec::new();
            walk(&self.root, &self.root, &mut out);
            out.sort();
            out
        }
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
        assert_eq!(
            s.user_dirs["DOWNLOAD"],
            "/run/media/root/Internal storage/Download"
        );
        // No access: an empty line.
        let m: crate::host_link::HostMsg = serde_json::from_str(r#"{"kind":"storage"}"#).unwrap();
        assert_eq!(m, crate::host_link::HostMsg::Storage(Storage::default()));
        // A path that isn't a string is a line that doesn't parse, not a guess.
        assert!(serde_json::from_str::<crate::host_link::HostMsg>(
            r#"{"kind":"storage","volumes":[{"label":"x","path":7}]}"#
        )
        .is_err());
    }

    #[test]
    fn sets_dirs_keeps_other_lines_and_puts_the_guests_own_back() {
        let g = guest();
        let f = &g.files;
        std::fs::create_dir_all(&f.config).unwrap();
        std::fs::write(
            f.user_dirs(),
            "# mine\nXDG_DESKTOP_DIR=\"$HOME/Desktop\"\nXDG_DOWNLOAD_DIR=\"$HOME/Downloads\"\n",
        )
        .unwrap();
        let (dl, docs) = (g.at("Download"), g.at("Documents"));
        let s = g.line(&[("DOWNLOAD", &dl), ("DOCUMENTS", &docs)]);
        let a = apply(f, &s).unwrap();
        assert_eq!(a.user_dirs, 2);
        assert!(a.warnings.is_empty(), "{:?}", a.warnings);
        let t = g.user_dirs();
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
        let a = apply(f, &s).unwrap();
        assert_eq!((a.user_dirs, a.bookmarks), (0, 0));

        // Access revoked: Downloads comes back, Documents had no entry so it goes.
        let a = apply(f, &Storage::default()).unwrap();
        assert_eq!(a.user_dirs, 2);
        assert_eq!(
            g.user_dirs(),
            "# mine\nXDG_DESKTOP_DIR=\"$HOME/Desktop\"\nXDG_DOWNLOAD_DIR=\"$HOME/Downloads\"\n"
        );
        assert!(!f.state.exists(), "state left behind");
        assert_eq!(g.bookmarks(), "", "bookmark left behind");
    }

    #[test]
    fn writes_a_new_file_when_the_guest_has_none() {
        let g = guest();
        let music = g.at("Music");
        apply(&g.files, &g.line(&[("MUSIC", &music)])).unwrap();
        let t = g.user_dirs();
        assert!(
            t.starts_with("# This file is written by xdg-user-dirs-update"),
            "{t}"
        );
        assert!(t.ends_with(&format!("XDG_MUSIC_DIR=\"{music}\"\n")), "{t}");
    }

    #[test]
    fn a_change_made_after_droidc_stands() {
        let g = guest();
        let f = &g.files;
        std::fs::create_dir_all(&f.config).unwrap();
        std::fs::write(f.user_dirs(), "XDG_DOWNLOAD_DIR=\"$HOME/Downloads\"\n").unwrap();
        apply(f, &g.line(&[("DOWNLOAD", &g.at("Download"))])).unwrap();
        // The user points Downloads elsewhere by hand.
        std::fs::write(f.user_dirs(), "XDG_DOWNLOAD_DIR=\"/srv/dl\"\n").unwrap();
        let a = apply(f, &Storage::default()).unwrap();
        assert_eq!(a.user_dirs, 0);
        assert_eq!(g.user_dirs(), "XDG_DOWNLOAD_DIR=\"/srv/dl\"\n");
        assert!(!f.state.exists());
    }

    #[test]
    fn remembers_across_sessions() {
        let g = guest();
        let f = &g.files;
        std::fs::create_dir_all(&f.config).unwrap();
        std::fs::write(f.user_dirs(), "XDG_PICTURES_DIR=\"$HOME/Pictures\"\n").unwrap();
        let s = g.line(&[("PICTURES", &g.at("Pictures"))]);
        apply(f, &s).unwrap();
        // A later session sends the same, then a session without access.
        apply(f, &s).unwrap();
        apply(f, &Storage::default()).unwrap();
        assert_eq!(g.user_dirs(), "XDG_PICTURES_DIR=\"$HOME/Pictures\"\n");
    }

    #[test]
    fn skips_bad_names_and_paths() {
        let g = guest();
        let ok = g.at("Download");
        let up = format!("{}/../../etc", g.vol);
        let missing = g.at("Missing");
        let colon = g.at("a:b");
        std::fs::create_dir_all(&colon).unwrap();
        let file = g.at("file");
        std::fs::write(&file, "").unwrap();
        let s = g.line(&[
            ("DOWNLOAD", &ok),
            ("HOME", "/root"),
            ("MUSIC", "relative/Music"),
            ("VIDEOS", &up),
            ("DOCUMENTS", &missing),
            ("PICTURES", &colon),
            ("TEMPLATES", &file),
            ("DESKTOP", "/tmp/x\n"),
        ]);
        let a = apply(&g.files, &s).unwrap();
        assert_eq!(a.user_dirs, 1);
        assert_eq!(a.warnings.len(), 7, "{:#?}", a.warnings);
        let t = g.user_dirs();
        assert_eq!(
            t.lines().filter(|l| l.starts_with("XDG_")).count(),
            1,
            "{t}"
        );
        assert!(t.contains(&format!("XDG_DOWNLOAD_DIR=\"{ok}\"")), "{t}");
        // A missing folder was not made.
        assert!(!Path::new(&missing).exists());
    }

    #[test]
    fn symlinks_never_lead_out_of_a_volume() {
        let g = guest();
        // Something the host never bound: the guest's own /etc, say.
        let outside = g.root.join("etc");
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, g.at("Escape")).unwrap();
        symlink("../../etc", g.at("Relative")).unwrap();
        // A volume that is itself a symlink, and one under a symlinked parent.
        symlink(&outside, g.root.join("vol-link")).unwrap();
        symlink(g.root.join("media"), g.root.join("media-link")).unwrap();
        // Even a link that stays inside the volume: it is checked by where it is, not by where it goes.
        symlink(g.at("Download"), g.at("Dl-link")).unwrap();
        // A link partway along: a real folder beyond it.
        std::fs::create_dir_all(outside.join("Music")).unwrap();
        let mut s = g.line(&[
            ("DOWNLOAD", &g.at("Escape")),
            ("DOCUMENTS", &g.at("Relative")),
            ("MUSIC", &g.at("Escape/Music")),
            ("VIDEOS", &g.at("Dl-link")),
        ]);
        for p in [
            g.root.join("vol-link"),
            g.root.join("media-link/Internal storage"),
        ] {
            s.volumes.push(Volume {
                label: "Linked".into(),
                path: p.display().to_string(),
                ..Default::default()
            });
        }
        let a = apply(&g.files, &s).unwrap();
        assert_eq!(a.user_dirs, 0);
        assert_eq!(a.warnings.len(), 6, "{:#?}", a.warnings);
        assert!(
            a.warnings.iter().all(|w| w.contains("symlink")),
            "{:#?}",
            a.warnings
        );
        // Only the real volume is bookmarked.
        assert_eq!(
            g.bookmarks(),
            format!("{} Internal storage\n", file_uri(&g.vol))
        );
        assert!(!g.user_dirs().contains("XDG_DOWNLOAD_DIR"));
    }

    #[test]
    fn user_dirs_must_be_in_a_volume_from_the_same_line() {
        let g = guest();
        // A real directory, but not one the host said it bound.
        let elsewhere = g.root.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let elsewhere = elsewhere.display().to_string();
        let a = apply(
            &g.files,
            &g.line(&[("DOWNLOAD", &elsewhere), ("MUSIC", &g.vol)]),
        )
        .unwrap();
        assert_eq!(a.user_dirs, 1, "the volume itself may be a user dir");
        assert_eq!(a.warnings.len(), 1, "{:#?}", a.warnings);
        assert!(a.warnings[0].contains("none of the volumes"), "{a:?}");
        // A sibling whose name starts like the volume's is not inside it.
        let sibling = format!("{} 2", g.vol);
        std::fs::create_dir_all(&sibling).unwrap();
        let a = apply(&g.files, &g.line(&[("DOWNLOAD", &sibling)])).unwrap();
        assert_eq!(a.warnings.len(), 1, "{:#?}", a.warnings);
        // Without the volume in the line, its folders aren't taken either.
        let mut s = g.line(&[("DOWNLOAD", &g.at("Download"))]);
        s.volumes.clear();
        let a = apply(&g.files, &s).unwrap();
        assert_eq!(a.warnings.len(), 1, "{:#?}", a.warnings);
        assert!(!g.user_dirs().contains("XDG_DOWNLOAD_DIR"));
    }

    #[test]
    fn volumes_are_never_the_guests_system_trees() {
        let g = guest();
        let mut s = Storage::default();
        // `/run` exists everywhere and holds `/run/droidc`: it is refused before it is opened.
        for p in [
            "/",
            "/etc",
            "/usr/share",
            "/proc",
            "/run/droidc/root",
            "/dev",
            "/run",
        ] {
            s.volumes.push(Volume {
                label: p.into(),
                path: p.into(),
                ..Default::default()
            });
        }
        s.user_dirs.insert("DOWNLOAD".into(), "/etc".into());
        s.user_dirs.insert("MUSIC".into(), "/run/droidc".into());
        let a = apply(&g.files, &s).unwrap();
        assert_eq!((a.user_dirs, a.bookmarks), (0, 0));
        assert_eq!(a.warnings.len(), 9, "{:#?}", a.warnings);
        assert!(
            a.warnings
                .iter()
                .any(|w| w.contains("\"/run\" is or holds the guest's /run/droidc")),
            "{:#?}",
            a.warnings
        );
        assert!(!g.files.bookmarks().exists());
    }

    #[test]
    fn system_trees_by_component() {
        for (p, want) in [
            ("/run", Some("/run/droidc")),
            ("/run/droidc/x", Some("/run/droidc")),
            ("/usr", Some("/usr")),
            ("/usr/share/x", Some("/usr")),
            ("/usr2", None),
            ("/run/media/root/Internal storage", None),
            ("/home/user", None),
        ] {
            assert_eq!(system_tree(Path::new(p)), want, "{p}");
        }
    }

    /// A user dir in a system tree is refused even if a volume holding that tree got through (it can't:
    /// [`volumes`] refuses it, this is the second check).
    #[test]
    fn user_dirs_are_never_in_the_guests_system_trees() {
        let run = Volume {
            label: "run".into(),
            path: "/run".into(),
            ..Default::default()
        };
        // Any directory descriptor: the system tree is refused before it is used (so the test doesn't
        // depend on the machine's own /run).
        let g = guest();
        let fd = check(&g.vol).unwrap();
        let vols = [(&run, fd)];
        let err = user_dir("/run/droidc", &vols).unwrap_err();
        assert!(err.contains("/run/droidc"), "{err}");
    }

    #[test]
    fn a_fifo_or_file_is_refused_without_opening_it() {
        let g = guest();
        let fifo = g.at("fifo");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            fifo.as_str(),
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        let file = g.at("file");
        std::fs::write(&file, "").unwrap();
        let mut s = g.line(&[("DOWNLOAD", &fifo), ("MUSIC", &format!("{file}/x"))]);
        s.volumes.push(Volume {
            label: "fifo".into(),
            path: fifo.clone(),
            ..Default::default()
        });
        // Opening a FIFO for reading would block here until a writer came.
        let a = apply(&g.files, &s).unwrap();
        assert_eq!(a.user_dirs, 0);
        assert_eq!(a.warnings.len(), 3, "{:#?}", a.warnings);
        assert!(
            a.warnings.iter().all(|w| w.contains("not a directory")),
            "{:#?}",
            a.warnings
        );
    }

    #[test]
    fn a_symlink_left_at_the_temporary_file_is_not_written_through() {
        let g = guest();
        let f = &g.files;
        std::fs::create_dir_all(&f.config).unwrap();
        let target = g.root.join("target");
        std::fs::write(&target, "untouched\n").unwrap();
        symlink(&target, f.config.join("user-dirs.droidc-tmp")).unwrap();
        let dl = g.at("Download");
        let a = apply(f, &g.line(&[("DOWNLOAD", &dl)])).unwrap();
        assert_eq!(a.user_dirs, 1);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched\n");
        assert!(g
            .user_dirs()
            .contains(&format!("XDG_DOWNLOAD_DIR=\"{dl}\"")));
        assert!(!f.config.join("user-dirs.droidc-tmp").exists());
        assert!(!f.user_dirs().is_symlink());
    }

    #[test]
    fn writes_nothing_but_its_own_files() {
        let g = guest();
        let before = g.tree();
        let mut s = g.line(&[("DOWNLOAD", &g.at("Download"))]);
        s.volumes.push(Volume {
            label: "SD card".into(),
            path: g.root.join("media/SD card").display().to_string(),
            removable: true,
            ..Default::default()
        });
        s.user_dirs.insert(
            "MUSIC".into(),
            g.root.join("media/SD card/Music").display().to_string(),
        );
        let a = apply(&g.files, &s).unwrap();
        assert_eq!(a.warnings.len(), 2, "{:#?}", a.warnings);
        let mut want = before.clone();
        want.extend(
            [
                "config",
                "config/gtk-3.0",
                "config/gtk-3.0/bookmarks",
                "config/user-dirs.dirs",
                "state",
                "state/droidc",
                "state/droidc/storage.json",
            ]
            .map(String::from),
        );
        want.sort();
        assert_eq!(g.tree(), want, "the missing SD card was not made");
        // Revoked: droidc's files are emptied or gone, the volume untouched.
        apply(&g.files, &Storage::default()).unwrap();
        let after: Vec<String> = g
            .tree()
            .into_iter()
            .filter(|p| !p.starts_with("config") && !p.starts_with("state"))
            .collect();
        assert_eq!(after, before);
    }

    #[test]
    fn bookmarks_each_volume_and_removes_only_its_own() {
        let g = guest();
        let f = &g.files;
        std::fs::create_dir_all(f.bookmarks().parent().unwrap()).unwrap();
        std::fs::write(f.bookmarks(), "file:///root/src src\n").unwrap();
        let sd = g.root.join("media/SD card");
        std::fs::create_dir_all(&sd).unwrap();
        let mut s = g.line(&[]);
        s.volumes.push(Volume {
            label: "SD\tcard\n".into(),
            path: sd.display().to_string(),
            primary: false,
            removable: true,
        });
        let a = apply(f, &s).unwrap();
        assert_eq!(a.bookmarks, 2);
        assert_eq!(
            g.bookmarks(),
            format!(
                "file:///root/src src\n{} Internal storage\n{} SD card\n",
                file_uri(&g.vol),
                file_uri(&sd.display().to_string())
            )
        );
        assert!(g.bookmarks().contains("/media/SD%20card SD card\n"));
        // The SD card comes out.
        s.volumes.pop();
        assert_eq!(apply(f, &s).unwrap().bookmarks, 1);
        apply(f, &Storage::default()).unwrap();
        assert_eq!(g.bookmarks(), "file:///root/src src\n");
    }

    #[test]
    fn quoting_and_uris() {
        assert_eq!(quote("/a \"b\" $c `d` \\e"), r#""/a \"b\" \$c \`d\` \\e""#);
        assert_eq!(file_uri("/a b/ü#?"), "file:///a%20b/%C3%BC%23%3F");
        assert!(clean("/run/media/root/x"));
        for bad in [
            "/", "x", "/a/../b", "/a/./b", "/a//b", "/a\nb", "/a\tb", "/a\0b", "",
        ] {
            assert!(!clean(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_broken_state_file_is_replaced() {
        let g = guest();
        let f = &g.files;
        std::fs::create_dir_all(f.state.parent().unwrap()).unwrap();
        std::fs::write(&f.state, "{not json").unwrap();
        let a = apply(f, &g.line(&[])).unwrap();
        assert_eq!(a.warnings.len(), 1, "{:?}", a.warnings);
        assert!(std::fs::read_to_string(&f.state)
            .unwrap()
            .contains("Internal%20storage"));
    }
}
