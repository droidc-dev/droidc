//! What the direct launcher needs from droidc beyond the deployment's own binds.
//!
//! The direct launcher (`crates/droidc-launch`) runs guest programs without proot. glibc makes a few
//! system calls at every program and thread start that Android's app filter traps; the launcher
//! answers each with a signal. `elfpatch` rewrites those call sites in a copy of the guest's loader
//! and libc, and the copies are bound over the originals. The deployment itself is never written:
//! the copies live in the container's state, under `direct/<deployment>/`, and a rollback or a new
//! deployment gets its own.
//!
//! All of it is an optimisation. When a file cannot be read or patched the launcher still works, a
//! little slower, and the spec says why in a warning.

use crate::apps::GuestFs;
use crate::layout::Root;
use crate::status::Bind;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Where the launcher looks for the hook it preloads into glibc programs. Selkie binds its
/// `libguesthook.so` there.
pub const HOOK_GUEST: &str = "/usr/lib/droidc/guesthook.so";

/// Where a glibc guest keeps its loader and libc. Each is resolved inside the guest, so a
/// merged-`/usr` link or a multiarch directory ends at the same file once.
const CANDIDATES: [&str; 10] = [
    "/lib64/ld-linux-x86-64.so.2",
    "/lib/ld-linux-aarch64.so.1",
    "/lib64/libc.so.6",
    "/usr/lib64/libc.so.6",
    "/lib/libc.so.6",
    "/usr/lib/libc.so.6",
    "/lib/x86_64-linux-gnu/libc.so.6",
    "/lib/aarch64-linux-gnu/libc.so.6",
    "/usr/lib/x86_64-linux-gnu/libc.so.6",
    "/usr/lib/aarch64-linux-gnu/libc.so.6",
];

#[derive(Debug, Default)]
pub struct Prepared {
    /// Patched copies, to bind over the guest files they were made from.
    pub binds: Vec<Bind>,
    pub warnings: Vec<String>,
}

fn patched_copy(source: &Path, dir: &Path) -> Result<Option<PathBuf>, String> {
    let meta = fs::metadata(source).map_err(|e| e.to_string())?;
    // Named by what the copy was made from, so an unchanged file is not read again.
    let name = format!(
        "{}.{}.{}",
        source.file_name().unwrap_or_default().to_string_lossy(),
        meta.len(),
        meta.mtime_nsec() as i128 + meta.mtime() as i128 * 1_000_000_000
    );
    let copy = dir.join(&name);
    let unchanged = dir.join(format!("{name}.unchanged"));
    if copy.is_file() {
        return Ok(Some(copy));
    }
    if unchanged.is_file() {
        return Ok(None);
    }
    let mut bytes = fs::read(source).map_err(|e| e.to_string())?;
    let report = elfpatch::patch(&mut bytes).map_err(|e| e.to_string())?;
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    if report.total() == 0 {
        // musl, or a libc built without these calls: nothing to bind. Remembered, so it is not
        // read on every start.
        fs::write(&unchanged, b"").map_err(|e| e.to_string())?;
        return Ok(None);
    }
    let temp = dir.join(format!("{name}.tmp-{}", std::process::id()));
    let written = fs::write(&temp, &bytes)
        .and_then(|()| fs::set_permissions(&temp, fs::Permissions::from_mode(0o755)))
        .and_then(|()| fs::rename(&temp, &copy));
    if let Err(e) = written {
        let _ = fs::remove_file(&temp);
        return Err(e.to_string());
    }
    Ok(Some(copy))
}

/// A link2symlink chain's first link: proot's stand-in for a hard link, an absolute link to a hidden
/// name beside the data. To the guest the name that holds it is the file.
fn is_chain(target: &Path) -> bool {
    target.is_absolute()
        && target.file_name().is_some_and(|n| {
            let n = n.to_string_lossy();
            n.starts_with(".l2s.") || n.starts_with(".proot.l2s.")
        })
}

/// The guest path `candidate` ends at, as the launcher's own walk sees it, and the host file there.
/// Symlinks are followed, but a link2symlink name is where the walk stops: that name is what the
/// launcher looks up in its binds, not the hidden data file behind it.
fn guest_file(guest: &GuestFs, candidate: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut path = candidate.to_path_buf();
    for _ in 0..40 {
        let dir = guest.resolve(path.parent()?)?;
        let name = path.file_name()?;
        let host = guest.host(&dir)?.join(name);
        let canonical = dir.join(name);
        match fs::read_link(&host) {
            Ok(target) if !is_chain(&target) => path = dir.join(target),
            _ => return host.is_file().then_some((canonical, host)),
        }
    }
    None
}

/// Makes (or finds) the patched copies for `deployment` and drops those of deployments that are no
/// longer current.
pub fn prepare(root: &Root, guest: &GuestFs, deployment: &str) -> Prepared {
    let mut out = Prepared::default();
    let base = root.cdir.join("direct");
    let dir = base.join(deployment);
    if let Ok(entries) = fs::read_dir(&base) {
        for entry in entries.flatten().filter(|e| e.file_name() != *deployment) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
    let mut seen: Vec<PathBuf> = Vec::new();
    for candidate in CANDIDATES {
        let Some((canonical, host)) = guest_file(guest, Path::new(candidate)) else {
            continue;
        };
        if seen.contains(&canonical) {
            continue;
        }
        seen.push(canonical.clone());
        match patched_copy(&host, &dir) {
            Ok(Some(copy)) => {
                let copy = std::path::absolute(&copy).unwrap_or(copy);
                out.binds.push(Bind {
                    host: copy.display().to_string(),
                    guest: canonical.display().to_string(),
                });
            }
            Ok(None) => {}
            Err(e) => out.warnings.push(format!(
                "{} runs unpatched (slower program and thread start): {e}",
                canonical.display()
            )),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in for a loader: one executable segment holding `mov eax, 273; syscall`.
    fn elf_with_a_trapped_call() -> Vec<u8> {
        let mut b = vec![0u8; 64 + 56];
        b[..6].copy_from_slice(b"\x7fELF\x02\x01");
        b[18..20].copy_from_slice(&62u16.to_le_bytes());
        b[32..40].copy_from_slice(&64u64.to_le_bytes());
        b[54..56].copy_from_slice(&56u16.to_le_bytes());
        b[56..58].copy_from_slice(&1u16.to_le_bytes());
        b[64..68].copy_from_slice(&1u32.to_le_bytes());
        b[68..72].copy_from_slice(&5u32.to_le_bytes());
        b[72..80].copy_from_slice(&120u64.to_le_bytes());
        b[96..104].copy_from_slice(&7u64.to_le_bytes());
        b.extend([0xb8, 0x11, 0x01, 0, 0, 0x0f, 0x05]);
        b
    }

    fn guest_with(files: &[(&str, &[u8])]) -> (tempfile::TempDir, Root, GuestFs) {
        let d = tempfile::tempdir().unwrap();
        let root = Root::new(d.path().join("root"));
        let rootfs = d.path().join("rootfs");
        fs::create_dir_all(rootfs.join("usr/lib64")).unwrap();
        std::os::unix::fs::symlink("usr/lib64", rootfs.join("lib64")).unwrap();
        for (path, contents) in files {
            fs::write(rootfs.join(path), contents).unwrap();
        }
        fs::create_dir_all(&root.cdir).unwrap();
        (d, root, GuestFs::new(rootfs, Vec::new()))
    }

    #[test]
    fn a_patched_copy_is_bound_over_the_file_it_was_made_from() {
        let elf = elf_with_a_trapped_call();
        let (d, root, guest) = guest_with(&[
            ("usr/lib64/ld-linux-x86-64.so.2", &elf),
            ("usr/lib64/libc.so.6", &elf),
        ]);
        let got = prepare(&root, &guest, "aaaa");
        assert!(got.warnings.is_empty(), "{:?}", got.warnings);
        // /lib64 is a link to /usr/lib64: each file once, under the path the guest ends at.
        let guests: Vec<&str> = got.binds.iter().map(|b| b.guest.as_str()).collect();
        assert_eq!(
            guests,
            ["/usr/lib64/ld-linux-x86-64.so.2", "/usr/lib64/libc.so.6"]
        );
        for bind in &got.binds {
            assert!(bind.host.contains("/direct/aaaa/"), "{}", bind.host);
            let copy = fs::read(&bind.host).unwrap();
            assert_eq!(copy.len(), elf.len());
            assert_eq!(copy[120..], [0x48, 0xc7, 0xc0, 0xda, 0xff, 0xff, 0xff]);
            assert_eq!(
                fs::metadata(&bind.host).unwrap().permissions().mode() & 0o777,
                0o755
            );
        }
        // The deployment's own files are as they were.
        assert_eq!(
            fs::read(d.path().join("rootfs/usr/lib64/libc.so.6")).unwrap(),
            elf
        );

        // A second call finds the copies; it does not write them again.
        let before = fs::metadata(&got.binds[0].host)
            .unwrap()
            .modified()
            .unwrap();
        let again = prepare(&root, &guest, "aaaa");
        assert_eq!(again.binds, got.binds);
        assert_eq!(
            fs::metadata(&again.binds[0].host)
                .unwrap()
                .modified()
                .unwrap(),
            before
        );

        // Another deployment gets its own, and the old one's go.
        let next = prepare(&root, &guest, "bbbb");
        assert!(next.binds[0].host.contains("/direct/bbbb/"));
        assert!(!root.cdir.join("direct/aaaa").exists());
    }

    #[test]
    fn a_link2symlink_name_is_bound_where_the_guest_sees_the_file() {
        // As an ostree image deploys under link2symlink: libc is a chain into the object store, and
        // the loader is reached through an ordinary relative link.
        let elf = elf_with_a_trapped_call();
        let (d, root, guest) = guest_with(&[]);
        let rootfs = d.path().join("rootfs");
        let objects = rootfs.join("sysroot/objects");
        fs::create_dir_all(&objects).unwrap();
        let (inter, data) = (
            objects.join(".l2s.libc0001"),
            objects.join(".l2s.libc0001.0002"),
        );
        fs::write(&data, &elf).unwrap();
        std::os::unix::fs::symlink(&data, &inter).unwrap();
        std::os::unix::fs::symlink(&inter, rootfs.join("usr/lib64/libc.so.6")).unwrap();
        fs::write(rootfs.join("usr/lib64/ld-2.39.so"), &elf).unwrap();
        std::os::unix::fs::symlink("ld-2.39.so", rootfs.join("usr/lib64/ld-linux-x86-64.so.2"))
            .unwrap();

        let got = prepare(&root, &guest, "aaaa");
        assert!(got.warnings.is_empty(), "{:?}", got.warnings);
        let guests: Vec<&str> = got.binds.iter().map(|b| b.guest.as_str()).collect();
        assert_eq!(guests, ["/usr/lib64/ld-2.39.so", "/usr/lib64/libc.so.6"]);
        assert_eq!(
            fs::read(&got.binds[1].host).unwrap()[120..],
            [0x48, 0xc7, 0xc0, 0xda, 0xff, 0xff, 0xff]
        );
        assert_eq!(
            fs::read(&data).unwrap(),
            elf,
            "the object store is not written"
        );
    }

    #[test]
    fn files_without_the_calls_are_left_unbound() {
        let mut plain = elf_with_a_trapped_call();
        plain[121] = 1; // mov eax, 1: write, which Android allows
        let (_d, root, guest) = guest_with(&[
            ("usr/lib64/libc.so.6", &plain),
            ("usr/lib64/ld-linux-x86-64.so.2", b"not a program"),
        ]);
        let got = prepare(&root, &guest, "aaaa");
        assert!(got.binds.is_empty());
        assert_eq!(got.warnings.len(), 1);
        assert!(
            got.warnings[0].starts_with("/usr/lib64/ld-linux-x86-64.so.2 runs unpatched"),
            "{}",
            got.warnings[0]
        );
        // An image without glibc at all: nothing to do, nothing to say.
        let (_d, root, guest) = guest_with(&[]);
        let got = prepare(&root, &guest, "aaaa");
        assert!(got.binds.is_empty() && got.warnings.is_empty());
    }
}
