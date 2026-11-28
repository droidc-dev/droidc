//! Open and Save dialogs from the guest's desktop, answered by Android's document picker.
//!
//! `droidc host-link` serves an `xdg-desktop-portal` backend, `org.freedesktop.impl.portal.FileChooser`
//! as `org.freedesktop.impl.portal.desktop.droidc`, and registers it the XDG way: a `droidc.portal`
//! file in `$XDG_DATA_HOME/xdg-desktop-portal/portals` and a `FileChooser=droidc` line in the user's
//! `portals.conf` (see [`install_backend`]). Apps that ask the FileChooser portal (Flatpak apps, and GTK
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

use crate::error::{Error, Result};
use crate::host_link::GuestMsg;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

pub const BUS_NAME: &str = "org.freedesktop.impl.portal.desktop.droidc";
pub const OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";
pub const INTERFACE: &str = "org.freedesktop.impl.portal.FileChooser";
/// The backend's name for `portals.conf`: the `.portal` file's stem.
pub const PORTAL_NAME: &str = "droidc";
/// What `portals.conf` prefers for the FileChooser: droidc, then the usual desktop backends for an
/// xdg-desktop-portal too old to read `.portal` files from `$XDG_DATA_HOME` (1.18 and earlier), which
/// would otherwise offer no FileChooser at all.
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

/// What ended a dialog on the guest's side.
#[derive(Debug)]
enum Outcome {
    Host(Answer),
    /// The app closed the request.
    Closed,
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
    /// Run-unique prefix for ids, so a restarted link never reuses a directory.
    epoch: u64,
    next: AtomicU64,
    pending: Mutex<HashMap<String, async_channel::Sender<Outcome>>>,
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
        let epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        Arc::new(Chooser {
            send,
            dir,
            epoch,
            next: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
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
        let tx = self.pending.lock().ok().and_then(|mut p| p.remove(&a.id));
        match tx {
            Some(tx) => tx.try_send(Outcome::Host(a)).is_ok(),
            None => false,
        }
    }

    fn close(&self, id: &str) {
        let tx = self.pending.lock().ok().and_then(|mut p| p.remove(id));
        if let Some(tx) = tx {
            let _ = tx.try_send(Outcome::Closed);
        }
    }

    /// Asks the host for one dialog and waits for its answer. Returns the portal's response and
    /// results.
    async fn ask(
        self: &Arc<Self>,
        server: &zbus::ObjectServer,
        handle: &OwnedObjectPath,
        mut req: Request,
    ) -> (u32, HashMap<String, OwnedValue>) {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let id = format!("{}-{n}", self.epoch);
        let dir = self.dir.join(&id);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            eprintln!("host-link: warn: file chooser: {}: {e}", dir.display());
            return (RESPONSE_OTHER, HashMap::new());
        }
        req.id = id.clone();
        req.dir = dir.to_string_lossy().into_owned();
        let (tx, rx) = async_channel::bounded(1);
        if let Ok(mut p) = self.pending.lock() {
            p.insert(id.clone(), tx);
        }
        let exported = server
            .at(
                handle.as_ref(),
                PortalRequest {
                    chooser: Arc::clone(self),
                    id: id.clone(),
                },
            )
            .await
            .unwrap_or(false);
        let mode = req.mode;
        let outcome = match (self.send)(&GuestMsg::FileChooser(req)) {
            Ok(()) => rx.recv().await.ok(),
            Err(e) => {
                eprintln!("host-link: warn: file chooser: {e}");
                None
            }
        };
        if let Ok(mut p) = self.pending.lock() {
            p.remove(&id);
        }
        if exported {
            let _ = server.remove::<PortalRequest, _>(handle.as_ref()).await;
        }
        match outcome {
            Some(Outcome::Host(a)) => self.results(mode, &id, &dir, a),
            Some(Outcome::Closed) | None => (RESPONSE_OTHER, HashMap::new()),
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
        for p in &paths {
            let ok = match mode {
                Mode::Open => p.is_file(),
                // The host may leave creating it to us.
                Mode::Save => std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)
                    .is_ok(),
            };
            if !ok {
                eprintln!("host-link: warn: file chooser: {} isn't there", p.display());
                return (RESPONSE_OTHER, HashMap::new());
            }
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

/// The `Request` object the portal frontend closes when the app gives up on a dialog.
struct PortalRequest {
    chooser: Arc<Chooser>,
    id: String,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Request")]
impl PortalRequest {
    fn close(&self) {
        self.chooser.close(&self.id);
    }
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

/// Serves the backend on the session bus. The connection serves while it is kept.
pub fn serve(chooser: Arc<Chooser>) -> Result<zbus::blocking::Connection> {
    let ctx = |e: zbus::Error| Error::internal(format!("session bus: {e}"));
    zbus::blocking::connection::Builder::session()
        .map_err(ctx)?
        .serve_at(OBJECT_PATH, Portal { chooser })
        .map_err(ctx)?
        .name(BUS_NAME)
        .map_err(ctx)?
        .replace_existing_names(true)
        .build()
        .map_err(ctx)
}

/// The `.portal` file that tells xdg-desktop-portal about the backend.
pub fn portal_file() -> String {
    format!("[portal]\nDBusName={BUS_NAME}\nInterfaces={INTERFACE};\n")
}

/// `portals.conf` with the FileChooser set to droidc, unless the user already chose one. Returns
/// `None` when nothing changes.
pub fn add_preference(conf: &str) -> Option<String> {
    let key = INTERFACE;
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
        if section == "[preferred]" {
            if let Some((k, _)) = t.split_once('=') {
                if k.trim() == key {
                    return None;
                }
            }
        }
    }
    let line = format!("{key}={PREFERENCE}");
    match preferred_at {
        Some(_) => {
            let mut at = preferred_end;
            while at > 0 && lines[at - 1].trim().is_empty() {
                at -= 1;
            }
            lines.insert(at, line);
        }
        None => {
            if lines.last().is_some_and(|l| !l.trim().is_empty()) {
                lines.push(String::new());
            }
            lines.push("[preferred]".into());
            lines.push(line);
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
pub fn install_backend(data_dir: &Path, config_dir: &Path, desktops: &str) -> Result<bool> {
    let portal = data_dir
        .join("xdg-desktop-portal/portals")
        .join(format!("{PORTAL_NAME}.portal"));
    let mut changed = write_if_changed(&portal, &portal_file())?;
    let conf = config_file(config_dir, desktops);
    let cur = std::fs::read_to_string(&conf).unwrap_or_default();
    if let Some(text) = add_preference(&cur) {
        changed |= write_if_changed(&conf, &text)?;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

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
            "[preferred]\norg.freedesktop.impl.portal.FileChooser=droidc;gnome;kde;gtk;\n"
        );
        assert!(add_preference(&t).is_none());

        let mine =
            "[preferred]\ndefault=gnome;gtk;\norg.freedesktop.impl.portal.FileChooser=kde;\n";
        assert!(add_preference(mine).is_none());

        let other = "[preferred]\ndefault=gnome;\n\n[other]\nx=y\n";
        let t = add_preference(other).unwrap();
        let ours = t.find("FileChooser=droidc").unwrap();
        assert!(ours < t.find("[other]").unwrap(), "{t}");
        assert!(t.contains("default=gnome;"));
    }

    #[test]
    fn the_backend_is_registered_in_xdg_dirs() {
        let tmp = std::env::temp_dir().join(format!("droidc-fc-{}", std::process::id()));
        let (data, config) = (tmp.join("data"), tmp.join("config"));
        assert!(install_backend(&data, &config, "GNOME").unwrap());
        let portal =
            std::fs::read_to_string(data.join("xdg-desktop-portal/portals/droidc.portal")).unwrap();
        assert!(portal.contains("DBusName=org.freedesktop.impl.portal.desktop.droidc\n"));
        assert!(
            std::fs::read_to_string(config.join("xdg-desktop-portal/portals.conf"))
                .unwrap()
                .contains("FileChooser=droidc;")
        );
        assert!(
            !install_backend(&data, &config, "GNOME").unwrap(),
            "nothing changes"
        );

        // A desktop's own file is the one read, so the line goes there.
        let gnome = config.join("xdg-desktop-portal/gnome-portals.conf");
        std::fs::write(&gnome, "[preferred]\ndefault=gnome;gtk;\n").unwrap();
        assert_eq!(config_file(&config, "ubuntu:GNOME"), gnome);
        assert!(install_backend(&data, &config, "ubuntu:GNOME").unwrap());
        assert!(std::fs::read_to_string(&gnome)
            .unwrap()
            .contains("FileChooser=droidc;"));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
