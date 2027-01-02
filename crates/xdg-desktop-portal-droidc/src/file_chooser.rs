//! Open and Save dialogs from a Linux app, answered by Android's document picker.
//!
//! Apps that ask the FileChooser portal (Flatpak apps, and GTK apps run with `GDK_DEBUG=portals`) get
//! Android's picker in place of GTK's dialog, through `org.freedesktop.impl.portal.FileChooser`.
//!
//! Each dialog is one [`host::Request::ChooseFiles`] with an `id` and a `dir`, a fresh directory in the
//! backend's files directory, which the host can write to too. The host opens `ACTION_OPEN_DOCUMENT` (or
//! `ACTION_CREATE_DOCUMENT` to save), copies what the person picked into `dir` under its display name,
//! and answers with those paths, or `cancelled`, or an `error`. Paths outside that request's `dir` are
//! refused.
//!
//! A saved file starts empty; its directory is watched, and each time an app finishes writing it (a
//! close after a write, or a rename into place) a [`host::Request::FileSaved`] tells the host to copy it
//! back to the document the person created on Android.
//!
//! Not yet: folders (`directory`), which Android hands out as a tree of documents rather than a path,
//! and `SaveFiles`. Flatpak apps see picks through [`crate::documents`], which stands in for the
//! document portal where FUSE can't run.

use crate::asks::Asks;
use crate::error::{Error, Result};
use crate::host::{self, Host};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

pub const INTERFACE: &str = "org.freedesktop.impl.portal.FileChooser";
/// Picks older than this are removed when the link starts.
pub const KEEP: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);

/// The portal's responses.
const RESPONSE_OK: u32 = 0;
const RESPONSE_CANCELLED: u32 = 1;
const RESPONSE_OTHER: u32 = 2;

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
                eprintln!("portal: warn: saved files: {e}");
            }
        }
    }

    /// Reads events until the link ends, reporting finished writes to `host`.
    fn run(self: Arc<Self>, host: &dyn Host) {
        let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 4096];
        let mut reader = rustix::fs::inotify::Reader::new(&self.fd, &mut buf);
        loop {
            let ev = match reader.next() {
                Ok(ev) => ev,
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => {
                    eprintln!("portal: warn: saved files: {e}");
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
                let msg = host::Request::FileSaved {
                    id,
                    path: path.to_string_lossy().into_owned(),
                };
                if let Err(e) = host.request(msg) {
                    eprintln!("portal: warn: saved files: {e}");
                }
            }
        }
    }
}

/// Dialogs waiting on the host.
pub(crate) struct Chooser {
    host: Arc<dyn Host>,
    dir: PathBuf,
    asks: Arc<Asks<Answer>>,
    saves: Option<Arc<Saves>>,
}

impl Chooser {
    /// A chooser that puts picks in `dir` and asks `host`. Starts the thread that
    /// watches saved files.
    pub(crate) fn new(host: Arc<dyn Host>, dir: PathBuf) -> Arc<Chooser> {
        let saves = Saves::new()
            .map_err(|e| eprintln!("portal: warn: saved files won't reach Android: {e}"))
            .ok();
        if let Some(s) = &saves {
            let (s, host) = (Arc::clone(s), Arc::clone(&host));
            std::thread::spawn(move || s.run(&*host));
        }
        Arc::new(Chooser {
            host,
            dir,
            asks: Asks::new(),
            saves,
        })
    }

    /// A picked file moved into the document store (see [`crate::documents`]).
    pub(crate) fn moved(&self, old: &Path, new: &Path) {
        if let Some(s) = &self.saves {
            s.moved(old, new);
        }
    }

    /// Removes picks left from earlier runs that are older than a week. The document store prunes
    /// its own.
    pub(crate) fn prune(&self) {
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
    pub(crate) fn answer(&self, a: Answer) -> bool {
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
            eprintln!("portal: warn: file chooser: {}: {e}", dir.display());
            return (RESPONSE_OTHER, HashMap::new());
        }
        req.id = id.clone();
        req.dir = dir.to_string_lossy().into_owned();
        let mode = req.mode;
        let send = || self.host.request(host::Request::ChooseFiles(req));
        match self.asks.ask(server, handle, &id, send).await {
            Ok(a) => self.results(mode, &id, &dir, a),
            Err(e) => {
                eprintln!("portal: file chooser: {e}");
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
            eprintln!("portal: warn: file chooser: the host says: {e}");
            return (RESPONSE_OTHER, HashMap::new());
        }
        let mut paths = Vec::new();
        for f in &a.files {
            match checked_path(dir, f) {
                Some(p) => paths.push(p),
                None => {
                    eprintln!(
                        "portal: warn: file chooser: refused {f:?}: not in {}",
                        dir.display()
                    );
                    return (RESPONSE_OTHER, HashMap::new());
                }
            }
        }
        if paths.is_empty() || (mode == Mode::Save && paths.len() != 1) {
            eprintln!("portal: warn: file chooser: the host answered with no file");
            return (RESPONSE_OTHER, HashMap::new());
        }
        if let Err(e) = prepare_pick(dir, mode, &paths) {
            eprintln!(
                "portal: warn: file chooser: invalid pick in {}: {e}",
                dir.display()
            );
            return (RESPONSE_OTHER, HashMap::new());
        }
        if mode == Mode::Save {
            match &self.saves {
                Some(s) => {
                    if let Err(e) = s.watch(id, &paths[0]) {
                        eprintln!("portal: warn: file chooser: {e}");
                    }
                }
                None => eprintln!("portal: warn: file chooser: the save won't reach Android"),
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

pub(crate) struct Portal {
    chooser: Arc<Chooser>,
}

impl Portal {
    pub(crate) fn new(chooser: Arc<Chooser>) -> Portal {
        Portal { chooser }
    }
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
            eprintln!("portal: file chooser: folders aren't picked on Android yet");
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
    fn requests_and_answers_as_json() {
        let r = Request {
            id: "5-1".into(),
            mode: Mode::Save,
            title: "Save As".into(),
            multiple: false,
            filters: vec![],
            current_name: Some("a.txt".into()),
            dir: "/run/droidc-files/5-1".into(),
        };
        let line = serde_json::to_string(&r).unwrap();
        assert_eq!(
            line,
            r#"{"id":"5-1","mode":"save","title":"Save As","multiple":false,"current_name":"a.txt","dir":"/run/droidc-files/5-1"}"#
        );
        let a: Answer = serde_json::from_str(r#"{"id":"5-1","cancelled":true}"#).unwrap();
        assert!(a.cancelled && a.files.is_empty());
    }
}
