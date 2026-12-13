//! A document portal that works without FUSE, so Flatpak apps can open and save files picked on Android.
//!
//! On a desktop, `xdg-document-portal` serves `org.freedesktop.portal.Documents` and mounts a FUSE file
//! system at `$XDG_RUNTIME_DIR/doc`. When a sandboxed app gets a file from the FileChooser portal, the
//! portal frontend registers it there (`AddFull`, or `AddNamedFull` to save) and hands the app
//! `$XDG_RUNTIME_DIR/doc/<doc id>/<name>`, and `flatpak run` binds `<mount point>/by-app/<app id>` into
//! the sandbox at `/run/flatpak/doc`, which `/run/user/<uid>/doc` points to. Android doesn't allow FUSE,
//! so that portal can't start in a droidc guest, and Flatpak apps never see what was picked.
//!
//! [`Store`] keeps the same layout as plain directories instead. A registered file is moved, not copied,
//! to `<store>/by-app/<app id>/<doc id>/<name>`, `<store>/<doc id>` points to that directory, and the file's
//! old path becomes a relative symlink to its new one, so both the host (which reads a saved file back
//! through its side of the container's `/run`) and the app see one file. Hard links would be simpler,
//! but Android refuses them. `$XDG_RUNTIME_DIR/doc` is made a symlink to the store, so the paths the
//! portal hands out are the ones the sandbox sees.
//!
//! Only files Android's picker delivered (in [`crate::file_chooser::files_dir`]) are registered; anything
//! else is refused, because moving a user's own file into the store would move it out from under them.
//! Permissions aren't enforced: an app sees every document registered for it, read and write.
//!
//! The store serves only where FUSE can't be used (no `/dev/fuse`), so a guest with a working
//! document portal keeps it. [`MODE_ENV`] overrides that (`on` or `off`). The container's user-services
//! keeper serves it from the start and host-link takes the name over (see [`serve_early`]), so the
//! portal frontend, which won't start without a document portal, never waits for host-link.

use crate::error::{Error, Result};
use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use zbus::zvariant::{OwnedFd, OwnedValue, Value};

pub const BUS_NAME: &str = "org.freedesktop.portal.Documents";
pub const OBJECT_PATH: &str = "/org/freedesktop/portal/documents";
/// `on` serves the store even where FUSE works, `off` never does; unset, it serves where FUSE can't.
pub const MODE_ENV: &str = "DROIDC_DOCUMENTS";
/// The store's directory under [`crate::file_chooser::files_dir`].
pub const STORE_DIR: &str = "doc";

/// `AddFull` flags (the portal's `DocumentAddFullFlags`).
const FLAG_REUSE_EXISTING: u32 = 1;
const FLAG_EXPORT_DIRECTORY: u32 = 8;

/// Whether to serve: [`MODE_ENV`], else whether FUSE is out of reach.
pub fn wanted() -> bool {
    match std::env::var(MODE_ENV).as_deref() {
        Ok("on") => true,
        Ok("off") => false,
        _ => std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/fuse")
            .is_err(),
    }
}

/// A Flatpak app id, as one plain directory name (`org.gnome.TextEditor`).
fn app_dir_name(app: &str) -> Option<&str> {
    let ok = !app.is_empty()
        && app.len() <= 255
        && !app.starts_with('.')
        && app
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    ok.then_some(app)
}

/// `name` if it is one plain file name.
fn plain(name: &str) -> Option<&str> {
    let mut c = Path::new(name).components();
    match (c.next(), c.next()) {
        (Some(Component::Normal(_)), None) if !name.contains('/') => Some(name),
        _ => None,
    }
}

/// A fresh document id: eight hex digits, as the portal makes them.
fn new_id() -> Result<String> {
    use std::io::Read;
    let mut b = [0u8; 4];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .map_err(|e| Error::internal(format!("random: {e}")))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// `to` written relative to the directory `from_dir`, both absolute and free of `..`.
fn relative(from_dir: &Path, to: &Path) -> PathBuf {
    let from: Vec<_> = from_dir.components().collect();
    let to_parts: Vec<_> = to.components().collect();
    let common = from
        .iter()
        .zip(&to_parts)
        .take_while(|(a, b)| a == b)
        .count();
    let mut out = PathBuf::new();
    for _ in common..from.len() {
        out.push("..");
    }
    for c in &to_parts[common..] {
        out.push(c);
    }
    out
}

/// Called with a registered file's old and new path, so a save being watched follows the file.
pub type OnMove = Box<dyn Fn(&Path, &Path) + Send + Sync>;

/// Documents kept as plain directories (see the module docs).
pub struct Store {
    /// Where picks land; only files directly in one of its pick directories are registered.
    files: PathBuf,
    /// The store: `<files>/doc`.
    root: PathBuf,
    /// What `GetMountPoint` answers: `$XDG_RUNTIME_DIR/doc` when that points to the store, else the store.
    mount: PathBuf,
    on_move: OnMove,
    /// Where each document's file was before it was registered.
    origins: Mutex<HashMap<String, PathBuf>>,
}

impl Store {
    /// A store in `<files>/doc`, linked from `runtime/doc` when that's free to take.
    pub fn new(files: &Path, runtime: Option<&Path>, on_move: OnMove) -> Result<Arc<Store>> {
        let root = files.join(STORE_DIR);
        std::fs::create_dir_all(root.join("by-app"))
            .map_err(|e| Error::internal(format!("{}: {e}", root.display())))?;
        let files = std::fs::canonicalize(files)
            .map_err(|e| Error::internal(format!("{}: {e}", files.display())))?;
        let root = files.join(STORE_DIR);
        let mount = match runtime {
            Some(rt) => match link_mount(&rt.join("doc"), &root) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("warn: documents: {e}; apps see picks at {}", root.display());
                    root.clone()
                }
            },
            None => root.clone(),
        };
        Ok(Arc::new(Store {
            files,
            root,
            mount,
            on_move,
            origins: Mutex::new(HashMap::new()),
        }))
    }

    pub fn mount_point(&self) -> &Path {
        &self.mount
    }

    /// Makes `by-app/<app>` for every installed Flatpak app, since `flatpak run` binds it and fails
    /// when it is missing.
    pub fn prepare_apps(&self) {
        for app in installed_apps() {
            let _ = std::fs::create_dir_all(self.root.join("by-app").join(app));
        }
    }

    /// Removes documents older than `keep`.
    pub fn prune(&self, keep: std::time::Duration) {
        let old = |p: &Path| {
            std::fs::symlink_metadata(p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > keep)
        };
        for app in read_names(&self.root.join("by-app")) {
            let dir = self.root.join("by-app").join(&app);
            for doc in read_names(&dir) {
                if old(&dir.join(&doc)) {
                    let _ = std::fs::remove_dir_all(dir.join(&doc));
                    let _ = std::fs::remove_file(self.root.join(&doc));
                }
            }
        }
        for doc in read_names(&self.root) {
            let p = self.root.join(&doc);
            if doc != "by-app" && old(&p) && !p.exists() {
                let _ = std::fs::remove_file(p);
            }
        }
    }

    /// Lets `app` see document `id`: a document registered for no app yet moves into the app's
    /// directory (the portal frontend adds a pick, then grants it). A document is for one app at most.
    pub fn grant(&self, id: &str, app: &str) -> Result<()> {
        let file = self
            .file(id)
            .ok_or_else(|| Error::not_found(format!("no document {id}")))?;
        match self.in_store(&file) {
            Some((owner, _)) if owner == app => return Ok(()),
            Some((owner, _)) => {
                return Err(Error::invalid(format!(
                    "document {id} is for {owner}; sharing it with {app} isn't supported"
                )))
            }
            None => {}
        }
        let a =
            app_dir_name(app).ok_or_else(|| Error::invalid(format!("{app:?} isn't an app id")))?;
        let ctx = |e: std::io::Error| Error::internal(format!("documents: {e}"));
        let from = self.root.join(id);
        let to = self.root.join("by-app").join(a).join(id);
        std::fs::create_dir_all(to.parent().unwrap_or(&self.root)).map_err(ctx)?;
        std::fs::rename(&from, &to).map_err(ctx)?;
        std::os::unix::fs::symlink(relative(&self.root, &to), &from).map_err(ctx)?;
        if let Some(name) = file.file_name() {
            (self.on_move)(&file, &to.join(name));
        }
        Ok(())
    }

    /// The document a path already is, as `(app, id)`, when it lies in the store.
    fn in_store(&self, path: &Path) -> Option<(String, String)> {
        let rest = path.strip_prefix(self.root.join("by-app")).ok()?;
        let parts: Vec<_> = rest.iter().filter_map(|p| p.to_str()).collect();
        match parts.as_slice() {
            [app, id, _name] => Some(((*app).to_string(), (*id).to_string())),
            _ => None,
        }
    }

    /// Registers the file at `path` (already resolved) for `app`, returning its document id.
    pub fn add(&self, path: &Path, app: &str, flags: u32) -> Result<String> {
        if flags & FLAG_EXPORT_DIRECTORY != 0 {
            return Err(Error::invalid("folders aren't documents here yet"));
        }
        if let Some((owner, id)) = self.in_store(path) {
            if owner == app || app.is_empty() {
                return Ok(id);
            }
            return Err(Error::invalid(format!(
                "document {id} belongs to {owner}; sharing it with {app} isn't supported"
            )));
        }
        let rest = path
            .strip_prefix(&self.files)
            .map_err(|_| Error::invalid(format!("{} wasn't picked on Android", path.display())))?;
        let parts: Vec<_> = rest.iter().filter_map(|p| p.to_str()).collect();
        let [pick, name] = parts.as_slice() else {
            return Err(Error::invalid(format!(
                "{} isn't a picked file",
                path.display()
            )));
        };
        if *pick == STORE_DIR || plain(name).is_none() {
            return Err(Error::invalid(format!(
                "{} isn't a picked file",
                path.display()
            )));
        }
        let meta = std::fs::symlink_metadata(path)
            .map_err(|e| Error::internal(format!("{}: {e}", path.display())))?;
        if !meta.is_file() {
            return Err(Error::invalid(format!(
                "{} isn't a plain file",
                path.display()
            )));
        }
        if flags & FLAG_REUSE_EXISTING != 0 {
            if let Some(id) = self.lookup(path) {
                return Ok(id);
            }
        }
        let id = loop {
            let id = new_id()?;
            if std::fs::symlink_metadata(self.root.join(&id)).is_err() {
                break id;
            }
        };
        let ctx = |e: std::io::Error| Error::internal(format!("documents: {e}"));
        let dir = match app_dir_name(app) {
            Some(a) => {
                let d = self.root.join("by-app").join(a).join(&id);
                std::fs::create_dir_all(&d).map_err(ctx)?;
                std::os::unix::fs::symlink(relative(&self.root, &d), self.root.join(&id))
                    .map_err(ctx)?;
                d
            }
            None if app.is_empty() => {
                let d = self.root.join(&id);
                std::fs::create_dir(&d).map_err(ctx)?;
                d
            }
            None => return Err(Error::invalid(format!("{app:?} isn't an app id"))),
        };
        let new = dir.join(name);
        std::fs::rename(path, &new).map_err(ctx)?;
        let parent = path.parent().unwrap_or(&self.files);
        if let Err(e) = std::os::unix::fs::symlink(relative(parent, &new), path) {
            eprintln!("host-link: warn: documents: {}: {e}", path.display());
        }
        (self.on_move)(path, &new);
        if let Ok(mut o) = self.origins.lock() {
            o.insert(id.clone(), path.to_path_buf());
        }
        Ok(id)
    }

    /// The document `path` (a picked file's old path, or its place in the store) already is.
    pub fn lookup(&self, path: &Path) -> Option<String> {
        if let Some((_, id)) = self.in_store(path) {
            return Some(id);
        }
        self.origins
            .lock()
            .ok()?
            .iter()
            .find(|(_, p)| p.as_path() == path)
            .map(|(id, _)| id.clone())
    }

    /// The file behind a document id.
    pub fn file(&self, id: &str) -> Option<PathBuf> {
        plain(id)?;
        let dir = std::fs::canonicalize(self.root.join(id)).ok()?;
        let name = read_names(&dir).into_iter().next()?;
        Some(dir.join(name))
    }

    /// Documents registered for `app`: id to file.
    pub fn list(&self, app: &str) -> HashMap<String, PathBuf> {
        let mut out = HashMap::new();
        let Some(a) = app_dir_name(app) else {
            return out;
        };
        let dir = self.root.join("by-app").join(a);
        for id in read_names(&dir) {
            if let Some(f) = self.file(&id) {
                out.insert(id, f);
            }
        }
        out
    }
}

/// `link` made a symlink to `root`, when it is missing, an empty directory or a symlink. Returns `link`.
fn link_mount(link: &Path, root: &Path) -> Result<PathBuf> {
    let ctx = |e: std::io::Error| Error::internal(format!("{}: {e}", link.display()));
    match std::fs::symlink_metadata(link) {
        Ok(m) if m.file_type().is_symlink() => {
            if std::fs::read_link(link).is_ok_and(|t| t == root) {
                return Ok(link.into());
            }
            std::fs::remove_file(link).map_err(ctx)?;
        }
        Ok(m) if m.is_dir() => {
            std::fs::remove_dir(link)
                .map_err(|e| Error::internal(format!("{} is in use ({e})", link.display())))?;
        }
        Ok(_) => return Err(Error::internal(format!("{} is in the way", link.display()))),
        Err(_) => {}
    }
    std::os::unix::fs::symlink(root, link).map_err(ctx)?;
    Ok(link.into())
}

fn read_names(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|it| {
            it.flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Flatpak app ids installed system-wide or for the user.
fn installed_apps() -> Vec<String> {
    let mut dirs = vec![std::env::var_os("FLATPAK_SYSTEM_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| "/var/lib/flatpak".into())];
    match std::env::var_os("FLATPAK_USER_DIR") {
        Some(d) => dirs.push(d.into()),
        None => {
            if let Some((data, _)) = crate::open::xdg_dirs() {
                dirs.push(data.join("flatpak"));
            }
        }
    }
    let mut apps: Vec<String> = dirs
        .iter()
        .flat_map(|d| read_names(&d.join("app")))
        .filter(|a| app_dir_name(a).is_some())
        .collect();
    apps.sort();
    apps.dedup();
    apps
}

/// The path an fd from the portal frontend names.
fn fd_path(fd: &OwnedFd) -> Result<PathBuf> {
    std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))
        .map_err(|e| Error::internal(format!("documents: an fd's path: {e}")))
}

fn fail(e: Error) -> zbus::fdo::Error {
    eprintln!("host-link: warn: documents: {e}");
    zbus::fdo::Error::Failed(e.to_string())
}

fn bytes(p: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    let mut b = p.as_os_str().as_bytes().to_vec();
    b.push(0);
    b
}

/// A path from `ay`, which may end in a NUL.
fn from_bytes(b: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    let b = b.strip_suffix(&[0]).unwrap_or(b);
    PathBuf::from(std::ffi::OsStr::from_bytes(b))
}

fn mount_extra(store: &Store) -> HashMap<String, OwnedValue> {
    let mut extra = HashMap::new();
    if let Ok(v) = OwnedValue::try_from(Value::from(bytes(store.mount_point()))) {
        extra.insert("mountpoint".to_string(), v);
    }
    extra
}

/// `a{sas}`: each app a document is for, and what it may do.
type AppPermissions = HashMap<String, Vec<String>>;

struct Portal {
    store: Arc<Store>,
}

#[zbus::interface(name = "org.freedesktop.portal.Documents")]
impl Portal {
    fn get_mount_point(&self) -> Vec<u8> {
        self.store.prepare_apps();
        bytes(self.store.mount_point())
    }

    fn add(
        &self,
        fd: OwnedFd,
        reuse_existing: bool,
        _persistent: bool,
    ) -> zbus::fdo::Result<String> {
        let path = fd_path(&fd).map_err(fail)?;
        let flags = if reuse_existing {
            FLAG_REUSE_EXISTING
        } else {
            0
        };
        self.store.add(&path, "", flags).map_err(fail)
    }

    fn add_named(
        &self,
        parent: OwnedFd,
        filename: Vec<u8>,
        reuse_existing: bool,
        _persistent: bool,
    ) -> zbus::fdo::Result<String> {
        let path = named(&parent, &filename).map_err(fail)?;
        let flags = if reuse_existing {
            FLAG_REUSE_EXISTING
        } else {
            0
        };
        self.store.add(&path, "", flags).map_err(fail)
    }

    fn add_full(
        &self,
        fds: Vec<OwnedFd>,
        flags: u32,
        app_id: String,
        _permissions: Vec<String>,
    ) -> zbus::fdo::Result<(Vec<String>, HashMap<String, OwnedValue>)> {
        let mut ids = Vec::new();
        for fd in &fds {
            let path = fd_path(fd).map_err(fail)?;
            ids.push(self.store.add(&path, &app_id, flags).map_err(fail)?);
        }
        Ok((ids, mount_extra(&self.store)))
    }

    fn add_named_full(
        &self,
        parent: OwnedFd,
        filename: Vec<u8>,
        flags: u32,
        app_id: String,
        _permissions: Vec<String>,
    ) -> zbus::fdo::Result<(String, HashMap<String, OwnedValue>)> {
        let path = named(&parent, &filename).map_err(fail)?;
        let id = self.store.add(&path, &app_id, flags).map_err(fail)?;
        Ok((id, mount_extra(&self.store)))
    }

    fn grant_permissions(
        &self,
        id: String,
        app_id: String,
        _p: Vec<String>,
    ) -> zbus::fdo::Result<()> {
        self.store.grant(&id, &app_id).map_err(fail)
    }

    fn revoke_permissions(
        &self,
        _id: String,
        _app_id: String,
        _p: Vec<String>,
    ) -> zbus::fdo::Result<()> {
        Err(zbus::fdo::Error::NotSupported(
            "permissions aren't kept here".into(),
        ))
    }

    fn delete(&self, _id: String) -> zbus::fdo::Result<()> {
        Err(zbus::fdo::Error::NotSupported(
            "documents are removed after a week".into(),
        ))
    }

    fn lookup(&self, filename: Vec<u8>) -> String {
        let p = from_bytes(&filename);
        let p = std::fs::canonicalize(&p).unwrap_or(p);
        self.store.lookup(&p).unwrap_or_default()
    }

    fn info(&self, id: String) -> zbus::fdo::Result<(Vec<u8>, AppPermissions)> {
        let file = self
            .store
            .file(&id)
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs(format!("no document {id}")))?;
        let mut apps = HashMap::new();
        if let Some(a) = self.store.in_store(&file).map(|(a, _)| a) {
            apps.insert(a, vec!["read".into(), "write".into()]);
        }
        Ok((bytes(&file), apps))
    }

    fn list(&self, app_id: String) -> HashMap<String, Vec<u8>> {
        self.store
            .list(&app_id)
            .into_iter()
            .map(|(id, f)| (id, bytes(&f)))
            .collect()
    }

    fn get_host_paths(&self, ids: Vec<String>) -> HashMap<String, Vec<u8>> {
        ids.into_iter()
            .filter_map(|id| self.store.file(&id).map(|f| (id, bytes(&f))))
            .collect()
    }

    #[zbus(property)]
    fn version(&self) -> u32 {
        5
    }
}

/// `filename` in the directory `parent` names. The chooser creates the save placeholder before
/// returning its URI; document registration must not create files at caller-supplied paths.
fn named(parent: &OwnedFd, filename: &[u8]) -> Result<PathBuf> {
    let dir = fd_path(parent)?;
    let name = from_bytes(filename);
    let name = name
        .to_str()
        .and_then(plain)
        .ok_or_else(|| Error::invalid(format!("{} isn't a file name", name.display())))?;
    let path = dir.join(name);
    // Resolve the alias left at an already registered pick so the store can reuse its id.
    std::fs::canonicalize(&path)
        .map_err(|e| Error::invalid(format!("{} isn't an existing pick: {e}", path.display())))
}

/// Serves the store as `org.freedesktop.portal.Documents` for host-link, taking the name from whoever
/// holds it: the user-services keeper's early store (see [`serve_early`]), or a document portal that
/// allows replacement (`xdg-document-portal` does; where this store is wanted it can't mount FUSE, or
/// [`MODE_ENV`] asked for this one). Returns the connection and whether it got the name.
pub fn serve(store: Arc<Store>) -> Result<(zbus::blocking::Connection, bool)> {
    serve_with(store, true)
}

/// Serves the store from the container's user-services keeper, before any session or host-link starts
/// (#305). `xdg-desktop-portal` exits with status 1 when nothing answers for the document portal, and
/// under `systemd --user` the bus is never told, so every app that asked for the portal in the time
/// before host-link came up waited out its 25 s call timeout. This store answers from the start: the
/// mount point (the same `$XDG_RUNTIME_DIR/doc` host-link's store answers), and documents already
/// registered. Picks only come through host-link, which takes the name over when it starts; the keeper
/// waits in line and answers again if host-link goes.
pub fn serve_early(runtime: &Path) -> Result<(zbus::blocking::Connection, bool)> {
    let store = Store::new(
        &crate::file_chooser::files_dir(),
        Some(runtime),
        Box::new(|_, _| {}),
    )?;
    serve_with(store, false)
}

/// `take`: replace the name's owner rather than wait in line behind it.
fn serve_with(store: Arc<Store>, take: bool) -> Result<(zbus::blocking::Connection, bool)> {
    use zbus::fdo::RequestNameFlags as F;
    let ctx = |e: zbus::Error| Error::internal(format!("session bus: {e}"));
    let conn = zbus::blocking::connection::Builder::session()
        .map_err(ctx)?
        .serve_at(OBJECT_PATH, Portal { store })
        .map_err(ctx)?
        .build()
        .map_err(ctx)?;
    crate::dbus_properties::cover::<Portal, _>(&conn.object_server(), OBJECT_PATH).map_err(ctx)?;
    let flags = if take {
        F::AllowReplacement | F::ReplaceExisting
    } else {
        F::AllowReplacement.into()
    };
    let reply = conn.request_name_with_flags(BUS_NAME, flags).map_err(ctx)?;
    let owner = matches!(
        reply,
        zbus::fdo::RequestNameReply::PrimaryOwner | zbus::fdo::RequestNameReply::AlreadyOwner
    );
    Ok((conn, owner))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("droidc-docs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    type Moves = Arc<Mutex<Vec<(PathBuf, PathBuf)>>>;

    fn store(files: &Path, runtime: Option<&Path>) -> (Arc<Store>, Moves) {
        let moves = Arc::new(Mutex::new(Vec::new()));
        let m = Arc::clone(&moves);
        let s = Store::new(
            files,
            runtime,
            Box::new(move |a, b| m.lock().unwrap().push((a.into(), b.into()))),
        )
        .unwrap();
        (s, moves)
    }

    #[test]
    fn relative_paths() {
        assert_eq!(
            relative(Path::new("/a/b"), Path::new("/a/doc/x/y")),
            PathBuf::from("../doc/x/y")
        );
        assert_eq!(
            relative(Path::new("/a"), Path::new("/a/b")),
            PathBuf::from("b")
        );
    }

    #[test]
    fn app_ids() {
        assert!(app_dir_name("org.gnome.TextEditor").is_some());
        assert!(app_dir_name("").is_none());
        assert!(app_dir_name("../x").is_none());
        assert!(app_dir_name(".hidden").is_none());
    }

    #[test]
    fn a_pick_moves_into_the_apps_directory_and_its_old_path_follows() {
        let base = tmp("move");
        let files = base.join("files");
        let rt = base.join("rt");
        std::fs::create_dir_all(files.join("1-1")).unwrap();
        std::fs::create_dir_all(&rt).unwrap();
        std::fs::write(files.join("1-1/a.txt"), "hi").unwrap();
        let (s, moves) = store(&files, Some(&rt));
        let files = std::fs::canonicalize(&files).unwrap();
        assert_eq!(s.mount_point(), rt.join("doc"));
        let id = s
            .add(&files.join("1-1/a.txt"), "org.example.App", 0)
            .unwrap();
        let real = files
            .join("doc/by-app/org.example.App")
            .join(&id)
            .join("a.txt");
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "hi");
        // The host's path, the store's own path and the mount point's path all reach it.
        assert_eq!(
            std::fs::read_to_string(files.join("1-1/a.txt")).unwrap(),
            "hi"
        );
        assert_eq!(
            std::fs::read_to_string(files.join("doc").join(&id).join("a.txt")).unwrap(),
            "hi"
        );
        assert_eq!(
            std::fs::read_to_string(rt.join("doc").join(&id).join("a.txt")).unwrap(),
            "hi"
        );
        assert_eq!(
            moves.lock().unwrap()[0],
            (files.join("1-1/a.txt"), real.clone())
        );
        // Registering it again, by either path, gives the same document.
        assert_eq!(s.add(&real, "org.example.App", 0).unwrap(), id);
        assert_eq!(s.lookup(&files.join("1-1/a.txt")), Some(id.clone()));
        assert_eq!(s.list("org.example.App").get(&id), Some(&real));
        assert!(s.add(&real, "org.other.App", 0).is_err());
    }

    #[test]
    fn a_pick_added_for_no_app_moves_when_granted() {
        let base = tmp("grant");
        let files = base.join("files");
        std::fs::create_dir_all(files.join("1-1")).unwrap();
        std::fs::write(files.join("1-1/a.txt"), "hi").unwrap();
        let (s, moves) = store(&files, None);
        let files = std::fs::canonicalize(&files).unwrap();
        let id = s.add(&files.join("1-1/a.txt"), "", 0).unwrap();
        assert!(files.join("doc").join(&id).join("a.txt").is_file());
        s.grant(&id, "org.example.App").unwrap();
        let real = files
            .join("doc/by-app/org.example.App")
            .join(&id)
            .join("a.txt");
        assert!(real.is_file());
        assert_eq!(
            std::fs::read_to_string(files.join("1-1/a.txt")).unwrap(),
            "hi"
        );
        assert_eq!(moves.lock().unwrap().last().unwrap().1, real);
        s.grant(&id, "org.example.App").unwrap();
        assert!(s.grant(&id, "org.other.App").is_err());
    }

    #[test]
    fn files_that_werent_picked_are_refused() {
        let base = tmp("refuse");
        let files = base.join("files");
        std::fs::create_dir_all(files.join("1-1/sub")).unwrap();
        std::fs::write(base.join("mine.txt"), "x").unwrap();
        std::fs::write(files.join("1-1/sub/deep.txt"), "x").unwrap();
        let (s, _) = store(&files, None);
        let files = std::fs::canonicalize(&files).unwrap();
        assert!(s.add(&base.join("mine.txt"), "org.example.App", 0).is_err());
        assert!(s
            .add(&files.join("1-1/sub/deep.txt"), "org.example.App", 0)
            .is_err());
        assert!(s.add(&files.join("1-1/sub"), "org.example.App", 0).is_err());
        assert!(std::fs::read_to_string(base.join("mine.txt")).is_ok());
    }

    #[test]
    fn a_busy_doc_directory_is_left_alone() {
        let base = tmp("busy");
        let files = base.join("files");
        let rt = base.join("rt");
        std::fs::create_dir_all(rt.join("doc/stale")).unwrap();
        let (s, _) = store(&files, Some(&rt));
        assert!(s.mount_point().ends_with("files/doc"));
        assert!(rt.join("doc/stale").is_dir());
    }

    #[test]
    fn apps_get_their_directory_before_flatpak_binds_it() {
        let base = tmp("apps");
        let sys = base.join("sys");
        std::fs::create_dir_all(sys.join("app/org.example.App")).unwrap();
        std::env::set_var("FLATPAK_SYSTEM_DIR", &sys);
        std::env::set_var("FLATPAK_USER_DIR", base.join("user"));
        let (s, _) = store(&base.join("files"), None);
        s.prepare_apps();
        assert!(base.join("files/doc/by-app/org.example.App").is_dir());
    }
}
