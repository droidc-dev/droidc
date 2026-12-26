//! Small filesystem helpers.

use crate::error::{Context, Error, Result};
use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

/// Remove a tree without following symlinks, fixing permissions that block removal.
///
/// In each directory the symlinks go first. Under proot's link2symlink a hard link is a symlink to
/// a file beside the first name of its set, and unlinking that symlink renames the file: with the
/// file already gone, proot fails the unlink (as EPERM). An entry that is gone by the time it is
/// reached, because proot removed it with the last link, is not an error.
///
/// Every directory is made writable before anything goes. proot keeps a hard-link set's file in the
/// directory of its first name and renames it there as each name is unlinked, so removing a name in
/// one directory writes to another, which a deployment's cleared write bits would refuse: proot then
/// fails the unlink (as EPERM), as on an image whose equal files are linked across `/etc` and `/usr`.
pub fn rmtree(p: &Path) -> Result<()> {
    make_dirs_writable(p);
    rmtree_in(p, p)
}

/// Gives the owner every permission on each directory of the tree at `p`, without following symlinks.
/// Best effort: what can't be changed or listed is left for the removal to report.
fn make_dirs_writable(p: &Path) {
    if !fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()) {
        return;
    }
    let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o700));
    let Ok(rd) = fs::read_dir(p) else { return };
    for e in rd.flatten() {
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            make_dirs_writable(&e.path());
        }
    }
}

/// Unlink a symlink of the tree at `root`. A chain left half-updated by an earlier failed removal
/// keeps its intermediate link after the counted file is gone, and proot then refuses each name of
/// the set (EPERM): with the intermediate link removed first, which proot allows, the name goes.
fn unlink_symlink(p: &Path, root: &Path) -> std::io::Result<()> {
    match fs::remove_file(p) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            // Under proot the link reads as the file it stands for, so there is nothing to follow.
            let Ok(between) = fs::read_link(p) else {
                return Err(e);
            };
            let is_link = fs::symlink_metadata(&between).is_ok_and(|m| m.file_type().is_symlink());
            if !is_link || !between.starts_with(root) {
                return Err(e);
            }
            fs::remove_file(&between)?;
            fs::remove_file(p)
        }
        r => r,
    }
}

fn rmtree_in(p: &Path, root: &Path) -> Result<()> {
    fn gone(r: std::io::Result<()>) -> std::io::Result<()> {
        match r {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            r => r,
        }
    }
    let md = match fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).context(p.display()),
    };
    if !md.is_dir() {
        return gone(fs::remove_file(p)).context(p.display());
    }
    let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o700));
    let mut rest = Vec::new();
    for e in fs::read_dir(p).context(p.display())? {
        let e = e.context(p.display())?;
        if e.file_type().is_ok_and(|t| t.is_symlink()) {
            gone(unlink_symlink(&e.path(), root)).context(e.path().display())?;
        } else {
            rest.push(e.path());
        }
    }
    for e in rest {
        rmtree_in(&e, root)?;
    }
    gone(fs::remove_dir(p)).context(p.display())
}

/// Clear every write bit in a tree without following symlinks, keeping read and search bits, and
/// leaving the subtrees in `skip` and the non-directory inodes in `keep` (`(dev, ino)`, such as
/// files hard-linked from outside the tree) alone. Best effort: entries that cannot be changed
/// (owned by someone else) are counted, not fatal. Returns (changed, failed).
#[must_use]
pub fn clear_write_bits(p: &Path, skip: &[&Path], keep: &HashSet<(u64, u64)>) -> (u64, u64) {
    fn walk(p: &Path, skip: &[&Path], keep: &HashSet<(u64, u64)>, n: &mut (u64, u64)) {
        if skip.contains(&p) {
            return;
        }
        let Ok(md) = fs::symlink_metadata(p) else {
            return;
        };
        if md.file_type().is_symlink() || (!md.is_dir() && keep.contains(&(md.dev(), md.ino()))) {
            return;
        }
        let mode = md.mode() & 0o7777;
        if mode & 0o222 != 0 {
            match fs::set_permissions(p, fs::Permissions::from_mode(mode & !0o222)) {
                Ok(()) => n.0 += 1,
                Err(_) => n.1 += 1,
            }
        }
        if md.is_dir() {
            if let Ok(rd) = fs::read_dir(p) {
                for e in rd.flatten() {
                    walk(&e.path(), skip, keep, n);
                }
            }
        }
    }
    let mut n = (0, 0);
    walk(p, skip, keep, &mut n);
    n
}

/// du-like: allocated bytes of a tree (hard-linked inodes counted once, symlinks not followed).
pub fn disk_usage(p: &Path) -> u64 {
    fn walk(p: &Path, seen: &mut HashSet<(u64, u64)>, total: &mut u64) {
        let Ok(md) = fs::symlink_metadata(p) else {
            return;
        };
        if md.nlink() > 1 && !md.is_dir() && !seen.insert((md.dev(), md.ino())) {
            return;
        }
        *total += md.blocks() * 512;
        if md.is_dir() {
            if let Ok(rd) = fs::read_dir(p) {
                for e in rd.flatten() {
                    walk(&e.path(), seen, total);
                }
            }
        }
    }
    let mut total = 0;
    walk(p, &mut HashSet::new(), &mut total);
    total
}

/// Free bytes available to unprivileged users on the filesystem holding `p`.
pub fn free_space(p: &Path) -> Result<u64> {
    let s = rustix::fs::statvfs(p)
        .map_err(|e| Error::internal(format!("statvfs {}: {e}", p.display())))?;
    Ok(s.f_bavail.saturating_mul(s.f_frsize))
}

/// Copy a regular file's bytes and permission bits with a plain read/write loop. Deliberately not
/// `std::fs::copy`/`io::copy`, which use `copy_file_range`/`sendfile` through raw `syscall()`: those
/// can be killed (SIGSYS) by Android's app seccomp filter.
pub fn copy_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::io::{Read, Write};
    let mut r = fs::File::open(src)?;
    let mode = r.metadata()?.mode();
    let mut w = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(dst)?;
    let mut buf = vec![0u8; 128 * 1024];
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        w.write_all(&buf[..n])?;
    }
    w.set_permissions(fs::Permissions::from_mode(mode & 0o7777))
}

pub fn is_empty_dir(p: &Path) -> bool {
    match fs::read_dir(p) {
        Ok(mut rd) => rd.next().is_none(),
        Err(_) => true,
    }
}

/// SELinux label (`security.selinux`) of `p`; `follow` resolves a final symlink (needed for
/// `/proc/self/fd/N`). None without SELinux.
pub fn selinux_label(p: &Path, follow: bool) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; 512];
    let n = if follow {
        rustix::fs::getxattr(p, "security.selinux", &mut buf[..])
    } else {
        rustix::fs::lgetxattr(p, "security.selinux", &mut buf[..])
    }
    .ok()?;
    buf.truncate(n);
    Some(buf)
}

/// Give `p` (never followed) the SELinux label `label` unless it already has it. On Android a file
/// a root (su) process creates in app storage gets that process's MLS level instead of the app's
/// categories, and the app can then read but not write, rename or delete it; ownership alone does
/// not fix that. Best effort: without SELinux, or without permission, nothing happens.
pub fn inherit_selinux_label(p: &Path, label: Option<&[u8]>) {
    if let Some(l) = label {
        if selinux_label(p, false).as_deref() != Some(l) {
            let _ =
                rustix::fs::lsetxattr(p, "security.selinux", l, rustix::fs::XattrFlags::empty());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode_of(p: &Path) -> u32 {
        fs::symlink_metadata(p).unwrap().mode() & 0o7777
    }

    #[test]
    fn clear_write_bits_keeps_read_and_search() {
        let d = tempfile::tempdir().unwrap();
        let usr = d.path().join("usr");
        fs::create_dir_all(usr.join("bin")).unwrap();
        fs::write(usr.join("bin/tool"), b"x").unwrap();
        fs::set_permissions(usr.join("bin/tool"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(usr.join("data"), b"x").unwrap();
        fs::set_permissions(usr.join("data"), fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(usr.join("bin"), fs::Permissions::from_mode(0o1777)).unwrap();
        std::os::unix::fs::symlink("/nonexistent", usr.join("link")).unwrap();
        // a symlink to a file outside the tree is not followed
        let outside = d.path().join("outside");
        fs::write(&outside, b"x").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o666)).unwrap();
        std::os::unix::fs::symlink(&outside, usr.join("outside-link")).unwrap();
        // a file hard-linked from outside the tree is left alone when its inode is in `keep`
        fs::write(usr.join("shared"), b"x").unwrap();
        fs::set_permissions(usr.join("shared"), fs::Permissions::from_mode(0o644)).unwrap();
        fs::hard_link(usr.join("shared"), d.path().join("shared")).unwrap();
        let md = fs::metadata(d.path().join("shared")).unwrap();
        let keep = HashSet::from([(md.dev(), md.ino())]);
        fs::create_dir(usr.join("etc")).unwrap();
        fs::write(usr.join("etc/conf"), b"x").unwrap();
        let (changed, failed) = clear_write_bits(&usr, &[&usr.join("etc")], &keep);
        assert_eq!((changed, failed), (4, 0));
        assert_eq!(mode_of(&usr.join("etc/conf")) & 0o200, 0o200, "skipped");
        let mode = |p: &str| fs::symlink_metadata(usr.join(p)).unwrap().mode() & 0o7777;
        assert_eq!(mode("bin"), 0o1555);
        assert_eq!(mode("bin/tool"), 0o555);
        assert_eq!(mode("data"), 0o444);
        assert_eq!(mode("shared"), 0o644, "kept");
        assert_eq!(mode_of(&outside), 0o666, "not followed");
        assert_eq!(
            clear_write_bits(&usr, &[&usr.join("etc")], &keep),
            (0, 0),
            "idempotent"
        );
        assert_eq!(clear_write_bits(&usr, &[], &HashSet::new()), (3, 0));
        assert_eq!(mode("shared"), 0o444);
        // a sealed tree still goes away
        rmtree(&usr).unwrap();
        assert!(!usr.exists());
    }

    /// Needs SELinux (skips without it, e.g. on the CI runners): relabels a file to its
    /// directory's label, never through a symlink.
    #[test]
    fn selinux_label_is_inherited() {
        let d = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let Some(dir_label) = selinux_label(d.path(), false) else {
            eprintln!("skipped: no SELinux");
            return;
        };
        let f = d.path().join("f");
        fs::write(&f, "").unwrap();
        // give it some other valid label: the one of a file in /tmp
        let other = tempfile::NamedTempFile::new().unwrap();
        let Some(other_label) = selinux_label(other.path(), false).filter(|l| *l != dir_label)
        else {
            eprintln!("skipped: no second label to test with");
            return;
        };
        if rustix::fs::lsetxattr(
            &f,
            "security.selinux",
            &other_label,
            rustix::fs::XattrFlags::empty(),
        )
        .is_err()
        {
            eprintln!("skipped: not allowed to relabel");
            return;
        }
        let link = d.path().join("link");
        std::os::unix::fs::symlink(other.path(), &link).unwrap();
        inherit_selinux_label(&f, Some(&dir_label));
        assert_eq!(selinux_label(&f, false).as_deref(), Some(&dir_label[..]));
        inherit_selinux_label(&link, Some(&dir_label));
        assert_eq!(
            selinux_label(other.path(), false).as_deref(),
            Some(&other_label[..]),
            "symlink target untouched"
        );
        inherit_selinux_label(&f, None); // no-op without SELinux
    }

    #[test]
    fn rmtree_removes_a_link2symlink_set() {
        // proot's layout for two hard-linked names: each a symlink to an intermediate symlink,
        // which names the file that carries the link count.
        let d = tempfile::tempdir().unwrap();
        let t = d.path().join("t");
        fs::create_dir_all(t.join("bin")).unwrap();
        let fin = t.join("bin/.l2s.gcc0001.0002");
        let inter = t.join("bin/.l2s.gcc0001");
        fs::write(&fin, b"x").unwrap();
        std::os::unix::fs::symlink(&fin, &inter).unwrap();
        std::os::unix::fs::symlink(&inter, t.join("bin/gcc")).unwrap();
        std::os::unix::fs::symlink(&inter, t.join("bin/cc")).unwrap();
        rmtree(&t).unwrap();
        assert!(!t.exists());
    }

    #[test]
    fn rmtree_handles_readonly_and_symlinks() {
        let d = tempfile::tempdir().unwrap();
        let outside = d.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), b"x").unwrap();
        let t = d.path().join("t");
        fs::create_dir_all(t.join("a/b")).unwrap();
        fs::write(t.join("a/b/f"), b"x").unwrap();
        std::os::unix::fs::symlink(&outside, t.join("a/link")).unwrap();
        fs::set_permissions(t.join("a/b"), fs::Permissions::from_mode(0o500)).unwrap();
        fs::set_permissions(t.join("a"), fs::Permissions::from_mode(0o500)).unwrap();
        rmtree(&t).unwrap();
        assert!(!t.exists());
        assert!(outside.join("keep").exists());
    }

    /// Under proot, unlinking one name of a hard-link set renames the set's file in another
    /// directory, so that directory has to be writable before the first name goes.
    #[test]
    fn every_directory_is_writable_before_anything_is_removed() {
        let d = tempfile::tempdir().unwrap();
        let outside = d.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o500)).unwrap();
        let t = d.path().join("t");
        fs::create_dir_all(t.join("usr/etc/authselect")).unwrap();
        fs::create_dir_all(t.join("etc")).unwrap();
        std::os::unix::fs::symlink(&outside, t.join("etc/link")).unwrap();
        for dir in ["usr/etc/authselect", "usr/etc", "usr", "etc"] {
            fs::set_permissions(t.join(dir), fs::Permissions::from_mode(0o500)).unwrap();
        }
        make_dirs_writable(&t);
        for dir in ["usr/etc/authselect", "usr/etc", "usr", "etc"] {
            let mode = fs::metadata(t.join(dir)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{dir}");
        }
        // Not through a symlink.
        let mode = fs::metadata(&outside).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o500);
        rmtree(&t).unwrap();
        assert!(!t.exists());
    }

    #[test]
    fn du_counts_hardlinks_once() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("a"), vec![1u8; 100_000]).unwrap();
        let one = disk_usage(d.path());
        fs::hard_link(d.path().join("a"), d.path().join("b")).unwrap();
        assert_eq!(disk_usage(d.path()), one);
        assert!(free_space(d.path()).unwrap() > 0);
    }
}
