//! The portal frontend for an image that has none (#411).
//!
//! An app reaches `droidc host-link`'s portals through upstream's `xdg-desktop-portal`, which a plain image
//! under one app may lack. The host binds a bundle of it at [`FILE`] (`bundles/portal`: the frontend, the
//! permission store, and every library they load, with a loader of their own, so that the image's C library
//! doesn't matter). Where the image has no frontend, [`offer`] tells the session bus to have droidc start
//! the bundle's, which toolkits look for before they use portals at all: GTK ignores a portal that
//! can't be activated. An image that has one keeps it.
//!
//! [`run`] unpacks the bundle to the user's cache the first time something asks for a portal.

use crate::error::{Context, Error, Result};
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use zbus::blocking::Connection;

/// Where the host binds the bundle, a tar archive packed with zstd.
pub const FILE: &str = "/usr/lib/droidc/portal.tar.zst";
/// Overrides [`FILE`]; empty turns it off.
pub const FILE_ENV: &str = "DROIDC_PORTAL";

const FRONTEND: &str = "org.freedesktop.portal.Desktop";
/// The bundle's programs, and the names they have on the bus.
const PROGRAMS: [(&str, &str); 2] = [
    (FRONTEND, "xdg-desktop-portal"),
    (
        "org.freedesktop.impl.portal.PermissionStore",
        "xdg-permission-store",
    ),
];

/// First line of every file written here.
const MARK: &str = "# Written by droidc (droidc#411)";
/// Where bundles are unpacked, in the user's cache, each in a directory named after what is in it.
const CACHE: &str = "droidc/portal";

/// The bundle the host gave, if it did.
pub fn file() -> Option<PathBuf> {
    let file = match std::env::var_os(FILE_ENV) {
        Some(f) if f.is_empty() => return None,
        Some(f) => PathBuf::from(f),
        None => PathBuf::from(FILE),
    };
    file.is_file().then_some(file)
}

fn service_name(name: &str) -> String {
    format!("{name}.service")
}

/// Has the session bus start the bundle's programs through `droidc`, where no file in `data_dirs` has it
/// start the image's own frontend. Returns whether it does. Before the bus starts, which reads them then.
pub fn offer(runtime: &Path, data_dirs: &[PathBuf], droidc: &Path, bundle: bool) -> Result<bool> {
    let bus = runtime.join("dbus-1/services");
    for (name, _) in PROGRAMS {
        let path = bus.join(service_name(name));
        if fs::read_to_string(&path).is_ok_and(|t| t.starts_with(MARK)) {
            fs::remove_file(&path).context(path.display())?;
        }
    }
    let has = |name: &str| {
        let file = Path::new("dbus-1/services").join(service_name(name));
        data_dirs.iter().any(|d| d.join(&file).is_file())
    };
    if !bundle || has(FRONTEND) {
        return Ok(false);
    }
    // Private, as the bus makes them.
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&bus)
        .context(bus.display())?;
    for (name, program) in PROGRAMS {
        let path = bus.join(service_name(name));
        // Someone else's is theirs.
        if has(name) || path.symlink_metadata().is_ok() {
            continue;
        }
        let droidc = droidc.display();
        let text = format!(
            "{MARK}\n[D-BUS Service]\nName={name}\nExec={droidc} portal-bundle {program}\n"
        );
        fs::write(&path, text).context(path.display())?;
    }
    Ok(true)
}

/// The user's cache directory, by the XDG rules.
fn cache_home(var: impl Fn(&str) -> Option<OsString>) -> Result<PathBuf> {
    let dir = |name: &str| var(name).map(PathBuf::from).filter(|p| p.is_absolute());
    dir("XDG_CACHE_HOME")
        .or_else(|| dir("HOME").map(|h| h.join(".cache")))
        .ok_or_else(|| Error::not_found("no cache directory: HOME is not set"))
}

/// Unpacks `bundle` under `cache`, unless it is there, and removes others. Returns where it is.
fn unpack(bundle: &Path, cache: &Path) -> Result<PathBuf> {
    let packed = fs::read(bundle).context(bundle.display())?;
    let id = hex::encode(&Sha256::digest(&packed)[..8]);
    let all = cache.join(CACHE);
    let dir = all.join(&id);
    if dir.is_dir() {
        return Ok(dir);
    }
    fs::create_dir_all(&all).context(all.display())?;
    // The frontend and the store may come at once: each makes its own, and the first one's stays.
    let new = all.join(format!(".{id}.{}", std::process::id()));
    let made = zstd::stream::read::Decoder::new(packed.as_slice())
        .and_then(|tar| tar::Archive::new(tar).unpack(&new))
        .context(bundle.display());
    let made = made.and_then(|()| match fs::rename(&new, &dir) {
        Err(_) if dir.is_dir() => Ok(()),
        renamed => renamed.context(dir.display()),
    });
    if made.is_err() || new.exists() {
        let _ = fs::remove_dir_all(&new);
    }
    made?;
    for old in fs::read_dir(&all).into_iter().flatten().flatten() {
        let name = old.file_name();
        // One that is being made has a dot in front.
        if name != *id && !name.to_string_lossy().starts_with('.') {
            let _ = fs::remove_dir_all(old.path());
        }
    }
    Ok(dir)
}

/// The command that runs `program` of the bundle in `dir`.
fn command(dir: &Path, program: &str) -> Command {
    let mut c = Command::new(dir.join("ld.so"));
    c.arg("--library-path")
        .arg(dir.join("lib"))
        .arg(dir.join("bin").join(program))
        // The image's modules for GLib are made for the image's GLib.
        .env("GIO_MODULE_DIR", dir.join("none"));
    c
}

/// `droidc portal-bundle PROGRAM`, run by the session bus: becomes that program.
pub fn run(program: &str) -> Result<i32> {
    if !PROGRAMS.iter().any(|(_, p)| *p == program) {
        return Err(Error::not_found(format!("the bundle has no {program}")));
    }
    let bundle = file().ok_or_else(|| Error::not_found("no portal bundle from the host"))?;
    let dir = unpack(&bundle, &cache_home(|k| std::env::var_os(k))?)?;
    let e = command(&dir, program).exec();
    Err(Error::internal(format!("{program}: {e}")))
}

/// Ends the bundle's frontend if it runs, so that it reads its configuration again when it is asked next.
/// Returns whether it did.
pub fn stop(c: &Connection) -> bool {
    let pid = c
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetConnectionUnixProcessID",
            &(FRONTEND,),
        )
        .and_then(|m| m.body().deserialize::<u32>());
    let Some(pid) = pid.ok().and_then(|p| i32::try_from(p).ok()) else {
        return false;
    };
    let ours = fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|args| is_ours(&args));
    let pid = rustix::process::Pid::from_raw(pid).filter(|_| ours);
    pid.is_some_and(|p| rustix::process::kill_process(p, rustix::process::Signal::TERM).is_ok())
}

/// Whether a process with this command line is the bundle's frontend.
fn is_ours(args: &[u8]) -> bool {
    let args = String::from_utf8_lossy(args);
    let mut args = args.split('\0');
    args.next()
        .is_some_and(|a| a.contains(&format!("/{CACHE}/")) && a.ends_with("/ld.so"))
        && args.any(|a| a.ends_with("/bin/xdg-desktop-portal"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bundle_is_for_images_without_a_frontend() {
        let tmp = tempfile::tempdir().unwrap();
        let (run, data) = (tmp.path().join("run"), tmp.path().join("share"));
        let services = data.join("dbus-1/services");
        fs::create_dir_all(&services).unwrap();
        let dirs = [data];
        let offer = |bundle| offer(&run, &dirs, Path::new("/usr/bin/droidc"), bundle).unwrap();
        let written = |name: &str| {
            fs::read_to_string(run.join("dbus-1/services").join(service_name(name))).ok()
        };

        assert!(!offer(false), "the host gave none");
        assert_eq!(written(FRONTEND), None);
        assert!(offer(true));
        let text = written(FRONTEND).unwrap();
        assert!(
            text.ends_with(
                "\n[D-BUS Service]\nName=org.freedesktop.portal.Desktop\n\
                 Exec=/usr/bin/droidc portal-bundle xdg-desktop-portal\n"
            ),
            "{text}"
        );
        assert!(written(PROGRAMS[1].0).is_some());

        // The image has the store.
        fs::write(services.join(service_name(PROGRAMS[1].0)), "").unwrap();
        assert!(offer(true));
        assert_eq!(written(PROGRAMS[1].0), None);
        // And then the frontend as well.
        fs::write(services.join(service_name(FRONTEND)), "").unwrap();
        assert!(!offer(true));
        assert_eq!(written(FRONTEND), None);
    }

    fn pack(at: &Path, text: &str) {
        let file = fs::File::create(at).unwrap();
        let zstd = zstd::stream::write::Encoder::new(file, 1)
            .unwrap()
            .auto_finish();
        let mut tar = tar::Builder::new(zstd);
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o755);
        tar.append_data(&mut header, "./ld.so", text.as_bytes())
            .unwrap();
        tar.finish().unwrap();
    }

    #[test]
    fn a_bundle_is_unpacked_once_and_replaces_an_older_one() {
        let tmp = tempfile::tempdir().unwrap();
        let (bundle, cache) = (tmp.path().join("b"), tmp.path().join("cache"));
        pack(&bundle, "one");
        let one = unpack(&bundle, &cache).unwrap();
        assert_eq!(fs::read_to_string(one.join("ld.so")).unwrap(), "one");
        fs::write(one.join("kept"), "").unwrap();
        assert_eq!(unpack(&bundle, &cache).unwrap(), one);
        assert!(one.join("kept").exists());

        pack(&bundle, "two");
        let two = unpack(&bundle, &cache).unwrap();
        assert_eq!(fs::read_to_string(two.join("ld.so")).unwrap(), "two");
        let left: Vec<_> = fs::read_dir(cache.join(CACHE)).unwrap().flatten().collect();
        assert_eq!(left.len(), 1, "{left:?}");

        fs::write(&bundle, "not a bundle").unwrap();
        assert!(unpack(&bundle, &cache).is_err());
        assert!(two.exists(), "one that works stays");
        assert_eq!(fs::read_dir(cache.join(CACHE)).unwrap().count(), 1);
    }

    #[test]
    fn the_cache_follows_xdg() {
        let var = |cache: Option<&'static str>, home: Option<&'static str>| {
            cache_home(move |k| match k {
                "XDG_CACHE_HOME" => cache.map(Into::into),
                "HOME" => home.map(Into::into),
                _ => None,
            })
            .ok()
        };
        assert_eq!(var(Some("/c"), Some("/h")), Some("/c".into()));
        assert_eq!(var(Some("c"), Some("/h")), Some("/h/.cache".into()));
        assert_eq!(var(None, None), None);
    }

    #[test]
    fn only_the_bundles_frontend_is_ended() {
        let args = |program: &str| {
            let c = command(Path::new("/h/.cache/droidc/portal/0a"), program);
            let mut args = vec![c.get_program().to_owned()];
            args.extend(c.get_args().map(ToOwned::to_owned));
            args.join(std::ffi::OsStr::new("\0")).into_encoded_bytes()
        };
        assert!(is_ours(&args("xdg-desktop-portal")));
        assert!(!is_ours(&args("xdg-permission-store")));
        assert!(!is_ours(b"/usr/libexec/xdg-desktop-portal\0"));
    }
}
