//! Open and Save dialogs from the guest's desktop, answered by Android's document picker.
//!
//! `droidc host-link` serves an `xdg-desktop-portal` backend, `org.freedesktop.impl.portal.FileChooser`
//! as `org.freedesktop.impl.portal.desktop.droidc`, and registers it the XDG way: a `droidc.portal`
//! file in `$XDG_DATA_HOME/xdg-desktop-portal/portals` and a `FileChooser=droidc` line in the user's
//! `portals.conf` (see [`install_backend`]); an xdg-desktop-portal older than 1.20.1 gets a directory of
//! its own (see [`install_legacy_dir`]). Apps that ask the FileChooser portal (Flatpak apps, and GTK
//! apps run with `GDK_DEBUG=portals`) then get Android's picker in place of GTK's dialog.
//!
//! Each dialog is one `file-chooser` line to the host with an `id` and a `dir`, a fresh directory under
//! [`FILES_DIR`] in the container's `/run`, which the host can write to through its own side of that
//! bind. The host opens `ACTION_OPEN_DOCUMENT` (or `ACTION_CREATE_DOCUMENT` to save), copies what the
//! user picked into `dir` under its display name, and answers with one `file-chooser-result` line
//! listing those paths, or `cancelled`, or an `error`. Paths outside that request's `dir` are refused.
//!
//! A saved file starts empty; its directory is watched, and each time an app finishes writing it (a
//! close after a write, or a rename into place) a `file-saved` line tells the host to copy it back to
//! the document the user created on Android.
//!
//! Not yet: folders (`directory`), which Android hands out as a tree of documents rather than a path,
//! and `SaveFiles`. Flatpak apps see picks through [`crate::documents`], which stands in for the
//! document portal where FUSE can't run.

use crate::asks::Asks;
use crate::error::{Error, Result};
use crate::host_link::GuestMsg;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

pub const BUS_NAME: &str = "org.freedesktop.impl.portal.desktop.droidc";
pub const OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";
pub const INTERFACE: &str = "org.freedesktop.impl.portal.FileChooser";
/// The backend's name for `portals.conf`: the `.portal` file's stem.
pub const PORTAL_NAME: &str = "droidc";
/// What `portals.conf` prefers for the FileChooser: droidc, then the usual desktop backends, for when
/// droidc's backend isn't running or the portal can't see it.
const PREFERENCE: &str = "droidc;gnome;kde;gtk;";
/// Where picked files land in the guest: the container's own `/run`, which the host binds.
pub const FILES_DIR: &str = "/run/droidc-files";
/// Overrides [`FILES_DIR`] (tests).
pub const FILES_DIR_ENV: &str = "DROIDC_FILES_DIR";
/// Picks older than this are removed when the link starts.
pub const KEEP: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);

/// The portal's responses.
const RESPONSE_OK: u32 = 0;
const RESPONSE_CANCELLED: u32 = 1;
const RESPONSE_OTHER: u32 = 2;

/// The directory this guest's picks land in.
pub fn files_dir() -> PathBuf {
    std::env::var_os(FILES_DIR_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| FILES_DIR.into())
}

/// One filter of a dialog: a name and what it matches.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Filter {
    pub name: String,
    /// Glob patterns (`*.png`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub patterns: Vec<String>,
    /// MIME types (`image/png`), which Android's picker filters on.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mime_types: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    Open,
    Save,
}

/// A dialog, as the host is asked to show it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Request {
    pub id: String,
    pub mode: Mode,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub title: String,
    /// More than one file may be picked (open only).
    pub multiple: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<Filter>,
    /// The suggested name (save only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_name: Option<String>,
    /// Where the host puts the files, in the guest's paths.
    pub dir: String,
}

/// The host's answer to one dialog.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Answer {
    pub id: String,
    /// The files, in the request's `dir`.
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub cancelled: bool,
    #[serde(default)]
    pub error: Option<String>,
}

/// `a(sa(us))`: the portal's filters, each a name and `(0, glob)` or `(1, mime type)` entries.
type PortalFilters = Vec<(String, Vec<(u32, String)>)>;

/// The portal's filters, as the host gets them.
pub fn filters_from(portal: PortalFilters) -> Vec<Filter> {
    portal
        .into_iter()
        .map(|(name, entries)| {
            let mut f = Filter {
                name,
                ..Default::default()
            };
            for (kind, value) in entries {
                match kind {
                    0 => f.patterns.push(value),
                    1 => f.mime_types.push(value),
                    _ => {}
                }
            }
            f
        })
        .collect()
}

/// A `file://` URI for `path`, percent-encoding all but unreserved characters and `/`.
pub fn file_uri(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut s = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

/// `name` if it can stand as one file in a pick's directory.
fn plain_name(name: &str) -> Option<&str> {
    let mut parts = Path::new(name).components();
    match (parts.next(), parts.next()) {
        (Some(Component::Normal(_)), None)
            if !name.contains('/') && !name.chars().any(|c| c.is_control()) =>
        {
            Some(name)
        }
        _ => None,
    }
}

/// The host's path if it names one file directly in `dir`.
pub fn checked_path(dir: &Path, path: &str) -> Option<PathBuf> {
    let p = Path::new(path);
    let name = p.strip_prefix(dir).ok()?.to_str()?;
    plain_name(name)?;
    Some(dir.join(name))
}

fn prepare_pick(dir: &Path, mode: Mode, paths: &[PathBuf]) -> rustix::io::Result<()> {
    use rustix::fs::{fstat, open, openat, statat, AtFlags, FileType, OFlags};
    let dir = open(
        dir,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )?;
    for path in paths {
        let name = path.file_name().ok_or(rustix::io::Errno::INVAL)?;
        let meta = match mode {
            Mode::Open => statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)?,
            Mode::Save => {
                // Selkie can leave the placeholder to us. Never follow a link or block on a FIFO.
                let file = openat(
                    &dir,
                    name,
                    OFlags::CREATE
                        | OFlags::WRONLY
                        | OFlags::NOFOLLOW
                        | OFlags::NONBLOCK
                        | OFlags::CLOEXEC,
                    rustix::fs::Mode::from_raw_mode(0o666),
                )?;
                fstat(&file)?
            }
        };
        if FileType::from_raw_mode(meta.st_mode) != FileType::RegularFile {
            return Err(rustix::io::Errno::INVAL);
        }
    }
    Ok(())
}

/// Watches saved files and reports each finished write.
struct Saves {
    fd: rustix::fd::OwnedFd,
    /// Watch descriptor to (request id, file name, path).
    watched: Mutex<HashMap<i32, (String, String, PathBuf)>>,
}

impl Saves {
    fn new() -> Result<Arc<Saves>> {
        use rustix::fs::inotify;
        let fd = inotify::init(inotify::CreateFlags::CLOEXEC)
            .map_err(|e| Error::internal(format!("inotify: {e}")))?;
        Ok(Arc::new(Saves {
            fd,
            watched: Mutex::new(HashMap::new()),
        }))
    }

    fn watch(&self, id: &str, path: &Path) -> Result<()> {
        use rustix::fs::inotify::{self, WatchFlags};
        let dir = path
            .parent()
            .ok_or_else(|| Error::internal("no directory"))?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| Error::internal("no file name"))?;
        let wd = inotify::add_watch(
            &self.fd,
            dir,
            WatchFlags::CLOSE_WRITE | WatchFlags::MOVED_TO,
        )
        .map_err(|e| Error::internal(format!("watching {}: {e}", dir.display())))?;
        self.watched
            .lock()
            .map_err(|_| Error::internal("lock poisoned"))?
            .insert(wd, (id.into(), name.into(), path.into()));
        Ok(())
    }

    /// A saved file moved (into the document store): watch it at `new` as well, under the same request.
    fn moved(&self, old: &Path, new: &Path) {
        let id = self.watched.lock().ok().and_then(|w| {
            w.values()
                .find(|(_, _, p)| p.as_path() == old)
                .map(|(id, _, _)| id.clone())
        });
        if let Some(id) = id {
            if let Err(e) = self.watch(&id, new) {
                eprintln!("host-link: warn: saved files: {e}");
            }
        }
    }

    /// Reads events until the link ends, reporting finished writes through `send`.
    fn run(self: Arc<Self>, send: crate::host_link::SendLine) {
        let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 4096];
        let mut reader = rustix::fs::inotify::Reader::new(&self.fd, &mut buf);
        loop {
            let ev = match reader.next() {
                Ok(ev) => ev,
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => {
                    eprintln!("host-link: warn: saved files: {e}");
                    return;
                }
            };
            let Some(name) = ev.file_name().and_then(|n| n.to_str().ok()) else {
                continue;
            };
            let hit = self.watched.lock().ok().and_then(|w| {
                w.get(&ev.wd())
                    .filter(|(_, want, _)| want == name)
                    .map(|(id, _, path)| (id.clone(), path.clone()))
            });
            if let Some((id, path)) = hit {
                let msg = GuestMsg::FileSaved {
                    id,
                    path: path.to_string_lossy().into_owned(),
                };
                if let Err(e) = send(&msg) {
                    eprintln!("host-link: warn: saved files: {e}");
                }
            }
        }
    }
}

/// Dialogs waiting on the host.
pub struct Chooser {
    send: crate::host_link::SendLine,
    dir: PathBuf,
    asks: Arc<Asks<Answer>>,
    saves: Option<Arc<Saves>>,
}

impl Chooser {
    /// A chooser that puts picks in `dir` and writes requests with `send`. Starts the thread that
    /// watches saved files.
    pub fn new(send: crate::host_link::SendLine, dir: PathBuf) -> Arc<Chooser> {
        let saves = Saves::new()
            .map_err(|e| eprintln!("host-link: warn: saved files won't reach Android: {e}"))
            .ok();
        if let Some(s) = &saves {
            let (s, send) = (Arc::clone(s), send.clone());
            std::thread::spawn(move || s.run(send));
        }
        Arc::new(Chooser {
            send,
            dir,
            asks: Asks::new(),
            saves,
        })
    }

    /// A picked file moved into the document store (see [`crate::documents`]).
    pub fn moved(&self, old: &Path, new: &Path) {
        if let Some(s) = &self.saves {
            s.moved(old, new);
        }
    }

    /// Removes picks left from earlier runs that are older than a week. The document store prunes
    /// its own.
    pub fn prune(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for e in entries.flatten() {
            if e.file_name() == crate::documents::STORE_DIR {
                continue;
            }
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > KEEP);
            if old {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }

    /// Hands the host's answer to the dialog waiting on it. False when none is.
    pub fn answer(&self, a: Answer) -> bool {
        self.asks.answer(&a.id.clone(), a)
    }

    /// Asks the host for one dialog and waits for its answer. Returns the portal's response and
    /// results.
    async fn ask(
        self: &Arc<Self>,
        server: &zbus::ObjectServer,
        handle: &OwnedObjectPath,
        mut req: Request,
    ) -> (u32, HashMap<String, OwnedValue>) {
        let id = self.asks.id();
        let dir = self.dir.join(&id);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            eprintln!("host-link: warn: file chooser: {}: {e}", dir.display());
            return (RESPONSE_OTHER, HashMap::new());
        }
        req.id = id.clone();
        req.dir = dir.to_string_lossy().into_owned();
        let mode = req.mode;
        let send = || (self.send)(&GuestMsg::FileChooser(req));
        match self.asks.ask(server, handle, &id, send).await {
            Ok(a) => self.results(mode, &id, &dir, a),
            Err(e) => {
                eprintln!("host-link: file chooser: {e}");
                (RESPONSE_OTHER, HashMap::new())
            }
        }
    }

    fn results(
        &self,
        mode: Mode,
        id: &str,
        dir: &Path,
        a: Answer,
    ) -> (u32, HashMap<String, OwnedValue>) {
        if a.cancelled {
            let _ = std::fs::remove_dir(dir);
            return (RESPONSE_CANCELLED, HashMap::new());
        }
        if let Some(e) = a.error {
            eprintln!("host-link: warn: file chooser: the host says: {e}");
            return (RESPONSE_OTHER, HashMap::new());
        }
        let mut paths = Vec::new();
        for f in &a.files {
            match checked_path(dir, f) {
                Some(p) => paths.push(p),
                None => {
                    eprintln!(
                        "host-link: warn: file chooser: refused {f:?}: not in {}",
                        dir.display()
                    );
                    return (RESPONSE_OTHER, HashMap::new());
                }
            }
        }
        if paths.is_empty() || (mode == Mode::Save && paths.len() != 1) {
            eprintln!("host-link: warn: file chooser: the host answered with no file");
            return (RESPONSE_OTHER, HashMap::new());
        }
        if let Err(e) = prepare_pick(dir, mode, &paths) {
            eprintln!(
                "host-link: warn: file chooser: invalid pick in {}: {e}",
                dir.display()
            );
            return (RESPONSE_OTHER, HashMap::new());
        }
        if mode == Mode::Save {
            match &self.saves {
                Some(s) => {
                    if let Err(e) = s.watch(id, &paths[0]) {
                        eprintln!("host-link: warn: file chooser: {e}");
                    }
                }
                None => eprintln!("host-link: warn: file chooser: the save won't reach Android"),
            }
        }
        let uris: Vec<String> = paths.iter().map(|p| file_uri(p)).collect();
        let mut out = HashMap::new();
        if let Ok(v) = OwnedValue::try_from(Value::from(uris)) {
            out.insert("uris".to_string(), v);
        }
        (RESPONSE_OK, out)
    }
}

fn opt_bool(options: &HashMap<String, OwnedValue>, key: &str) -> bool {
    options
        .get(key)
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(false)
}

fn opt_string(options: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    options
        .get(key)
        .and_then(|v| <&str>::try_from(v).ok())
        .map(str::to_string)
}

fn opt_filters(options: &HashMap<String, OwnedValue>) -> Vec<Filter> {
    options
        .get("filters")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| PortalFilters::try_from(v).ok())
        .map(filters_from)
        .unwrap_or_default()
}

struct Portal {
    chooser: Arc<Chooser>,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.FileChooser")]
impl Portal {
    async fn open_file(
        &self,
        #[zbus(object_server)] server: &zbus::ObjectServer,
        handle: OwnedObjectPath,
        _app_id: String,
        _parent_window: String,
        title: String,
        options: HashMap<String, OwnedValue>,
    ) -> (u32, HashMap<String, OwnedValue>) {
        if opt_bool(&options, "directory") {
            eprintln!("host-link: file chooser: folders aren't picked on Android yet");
            return (RESPONSE_OTHER, HashMap::new());
        }
        let req = Request {
            id: String::new(),
            mode: Mode::Open,
            title,
            multiple: opt_bool(&options, "multiple"),
            filters: opt_filters(&options),
            current_name: None,
            dir: String::new(),
        };
        self.chooser.ask(server, &handle, req).await
    }

    async fn save_file(
        &self,
        #[zbus(object_server)] server: &zbus::ObjectServer,
        handle: OwnedObjectPath,
        _app_id: String,
        _parent_window: String,
        title: String,
        options: HashMap<String, OwnedValue>,
    ) -> (u32, HashMap<String, OwnedValue>) {
        let req = Request {
            id: String::new(),
            mode: Mode::Save,
            title,
            multiple: false,
            filters: opt_filters(&options),
            current_name: opt_string(&options, "current_name").filter(|n| plain_name(n).is_some()),
            dir: String::new(),
        };
        self.chooser.ask(server, &handle, req).await
    }

    #[zbus(property)]
    fn version(&self) -> u32 {
        4
    }
}

/// The questions this host answers, each with the ones waiting; none for a host that doesn't.
#[derive(Clone, Default)]
pub struct Questions {
    pub access: Option<Arc<Asks<crate::access::Answer>>>,
    pub choose_app: Option<Arc<Asks<crate::app_chooser::Answer>>>,
}

impl Questions {
    /// `answers` is the host's list (see [`crate::host_link::ANSWERS_ENV`]).
    pub fn for_host(answers: &str) -> Questions {
        let has = |kind: &str| answers.split(',').any(|a| a.trim() == kind);
        Questions {
            access: has(crate::access::KIND).then(Asks::new),
            choose_app: has(crate::app_chooser::KIND).then(Asks::new),
        }
    }

    /// The portal interfaces the backend serves for them.
    fn interfaces(&self) -> impl Iterator<Item = &'static str> {
        [
            self.access.as_ref().map(|_| crate::access::INTERFACE),
            self.choose_app
                .as_ref()
                .map(|_| crate::app_chooser::INTERFACE),
        ]
        .into_iter()
        .flatten()
    }
}

/// Serves the backend on the session bus. The connection serves while it is kept.
pub fn serve(chooser: Arc<Chooser>, questions: &Questions) -> Result<zbus::blocking::Connection> {
    let ctx = |e: zbus::Error| Error::internal(format!("session bus: {e}"));
    let mut builder = zbus::blocking::connection::Builder::session().map_err(ctx)?;
    if let Some(asks) = &questions.access {
        let portal = crate::access::Portal {
            send: chooser.send.clone(),
            asks: Arc::clone(asks),
        };
        builder = builder.serve_at(OBJECT_PATH, portal).map_err(ctx)?;
    }
    if let Some(asks) = &questions.choose_app {
        let portal = crate::app_chooser::Portal {
            send: chooser.send.clone(),
            asks: Arc::clone(asks),
            data_dirs: crate::data_dirs::search(),
        };
        builder = builder.serve_at(OBJECT_PATH, portal).map_err(ctx)?;
    }
    let conn = builder
        .serve_at(
            OBJECT_PATH,
            crate::wallpaper::Portal {
                send: chooser.send.clone(),
                dir: chooser.dir.clone(),
            },
        )
        .map_err(ctx)?
        .serve_at(
            OBJECT_PATH,
            crate::print::Portal::new(chooser.send.clone(), chooser.dir.clone()),
        )
        .map_err(ctx)?
        .serve_at(
            OBJECT_PATH,
            crate::screencast::Portal::new(chooser.send.clone()),
        )
        .map_err(ctx)?
        .serve_at(OBJECT_PATH, Portal { chooser })
        .map_err(ctx)?
        .build()
        .map_err(ctx)?;
    crate::dbus_properties::cover::<Portal, _>(&conn.object_server(), OBJECT_PATH).map_err(ctx)?;
    conn.request_name(BUS_NAME).map_err(ctx)?;
    Ok(conn)
}

/// The interfaces droidc answers only where no desktop's backend does, which knows its own desktop
/// better: the questions, and sharing the screen.
const FALLBACKS: [&str; 3] = [
    crate::access::INTERFACE,
    crate::app_chooser::INTERFACE,
    crate::screencast::INTERFACE,
];
/// What `portals.conf` says for one of them then. GTK's backend comes after droidc's for an image that
/// gets it later, until the link starts again and takes the line out.
const FALLBACK_PREFERENCE: &str = "droidc;gtk;";

/// What droidc registers with xdg-desktop-portal.
#[derive(Debug, Clone, PartialEq)]
pub struct Registration {
    /// Every interface it serves.
    interfaces: Vec<&'static str>,
    /// Those of [`FALLBACKS`] it is to answer.
    fallbacks: Vec<&'static str>,
}

impl Registration {
    /// For a host that answers `questions`, beside the backends whose `.portal` files are in
    /// `portal_dirs`.
    pub fn new(questions: &Questions, portal_dirs: &[PathBuf]) -> Registration {
        let interfaces: Vec<&'static str> = [
            INTERFACE,
            crate::wallpaper::INTERFACE,
            crate::print::INTERFACE,
            crate::screencast::INTERFACE,
        ]
        .into_iter()
        .chain(questions.interfaces())
        .collect();
        let theirs = others_interfaces(portal_dirs);
        let fallbacks = FALLBACKS
            .into_iter()
            .filter(|i| interfaces.contains(i) && !theirs.iter().any(|t| t == i))
            .collect();
        Registration {
            interfaces,
            fallbacks,
        }
    }

    /// The `.portal` file that tells xdg-desktop-portal about the backend.
    fn portal_file(&self) -> String {
        format!(
            "[portal]\nDBusName={BUS_NAME}\nInterfaces={};\n",
            self.interfaces.join(";")
        )
    }

    /// `portals.conf` with droidc for each interface it is to answer and the user chose nothing for.
    /// `None` when nothing changes. `legacy` is for an older portal (see [`install_legacy_dir`]).
    fn preferences(&self, conf: &str, legacy: bool) -> Option<String> {
        let mut changed = None;
        for key in [
            INTERFACE,
            crate::wallpaper::INTERFACE,
            crate::print::INTERFACE,
        ] {
            let next = key_preference(changed.as_deref().unwrap_or(conf), key, legacy);
            changed = next.or(changed);
        }
        for key in FALLBACKS {
            let wanted = self.fallbacks.contains(&key);
            let next = fallback_preference(changed.as_deref().unwrap_or(conf), key, wanted);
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
            let groups = crate::apps::parse_groups(&text);
            let listed = groups.get("portal").and_then(|g| g.get("Interfaces"));
            found.extend(crate::apps::split_list(listed));
        }
    }
    found
}

/// Where xdg-desktop-portal finds `.portal` files, droidc's own among them.
pub fn portal_dirs() -> Vec<PathBuf> {
    crate::data_dirs::search()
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
        let mut reg = Registration::new(&Questions::default(), &[]);
        reg.fallbacks.clear();
        reg
    }

    fn add_preference(conf: &str) -> Option<String> {
        reg().preferences(conf, false)
    }

    #[test]
    fn filters_split_globs_from_mime_types() {
        let f = filters_from(vec![(
            "Images".into(),
            vec![
                (0, "*.png".into()),
                (1, "image/jpeg".into()),
                (7, "?".into()),
            ],
        )]);
        assert_eq!(f[0].name, "Images");
        assert_eq!(f[0].patterns, vec!["*.png"]);
        assert_eq!(f[0].mime_types, vec!["image/jpeg"]);
    }

    #[test]
    fn uris_are_percent_encoded() {
        assert_eq!(
            file_uri(Path::new("/run/droidc-files/1-2/My photo #1.png")),
            "file:///run/droidc-files/1-2/My%20photo%20%231.png"
        );
        assert_eq!(file_uri(Path::new("/a/é")), "file:///a/%C3%A9");
    }

    #[test]
    fn only_files_directly_in_the_request_dir_are_taken() {
        let d = Path::new("/run/droidc-files/1-2");
        assert_eq!(
            checked_path(d, "/run/droidc-files/1-2/a.txt"),
            Some(d.join("a.txt"))
        );
        assert_eq!(checked_path(d, "/run/droidc-files/1-2/../1-3/a.txt"), None);
        assert_eq!(checked_path(d, "/run/droidc-files/1-2/sub/a.txt"), None);
        assert_eq!(checked_path(d, "/run/droidc-files/1-3/a.txt"), None);
        assert_eq!(checked_path(d, "/etc/passwd"), None);
        assert_eq!(checked_path(d, "/run/droidc-files/1-2"), None);
        assert_eq!(checked_path(d, "/run/droidc-files/1-2/."), None);
    }

    #[test]
    fn requests_and_answers_on_the_wire() {
        let r = Request {
            id: "5-1".into(),
            mode: Mode::Save,
            title: "Save As".into(),
            multiple: false,
            filters: vec![],
            current_name: Some("a.txt".into()),
            dir: "/run/droidc-files/5-1".into(),
        };
        let line = serde_json::to_string(&GuestMsg::FileChooser(r)).unwrap();
        assert_eq!(
            line,
            r#"{"kind":"file-chooser","id":"5-1","mode":"save","title":"Save As","multiple":false,"current_name":"a.txt","dir":"/run/droidc-files/5-1"}"#
        );
        let a: Answer = serde_json::from_str(r#"{"id":"5-1","cancelled":true}"#).unwrap();
        assert!(a.cancelled && a.files.is_empty());
    }

    #[test]
    fn the_preference_is_added_once_and_the_users_choice_stays() {
        let t = add_preference("").unwrap();
        assert_eq!(
            t,
            "[preferred]\norg.freedesktop.impl.portal.FileChooser=droidc;gnome;kde;gtk;\n\
             org.freedesktop.impl.portal.Wallpaper=droidc;gnome;kde;gtk;\n\
             org.freedesktop.impl.portal.Print=droidc;gnome;kde;gtk;\n"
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
        let asked = Questions::for_host("access, choose-app");
        let fallbacks =
            |q: &Questions, dirs: &[PathBuf]| Registration::new(q, dirs).fallbacks.to_vec();
        // The host doesn't know the questions: they aren't served at all.
        let old = Registration::new(&Questions::for_host(""), &dirs);
        assert_eq!(old.fallbacks, [crate::screencast::INTERFACE]);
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
            [crate::access::INTERFACE, crate::app_chooser::INTERFACE]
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
             org.freedesktop.impl.portal.AppChooser\n",
        )
        .unwrap();
        let beside = Registration::new(&asked, &dirs);
        assert_eq!(beside.fallbacks, [""; 0]);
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
             org.freedesktop.impl.portal.Print=droidc;\n"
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
             org.freedesktop.impl.portal.Print=droidc;\n"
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
             org.freedesktop.impl.portal.Print=droidc;\n"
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
