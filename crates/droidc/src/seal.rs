//! Sealing a container in root mode: `droidc enter --seal`.
//!
//! Plain `enter` runs the guest as the machine's real root behind a chroot: guest root can mount,
//! signal Android's processes and read every other container. Sealed, the guest runs in a user
//! namespace of its own. Its ids 0 to 65535 are 65536 ids nothing else on the device uses, a
//! different run of them for each container, so guest root is nobody outside its container and no
//! two containers share an id.
//!
//! The files on disk keep the owners they have (the image's after `fix-ownership`, the app's
//! before): each tree the guest sees is mounted through an id-mapped mount (`mount_setattr(2)`,
//! Linux 5.12, on a filesystem that supports it) that shows on-disk id N as the container's id N.
//! Nothing is re-owned, and a container can still be entered unsealed afterwards.
//!
//! The order matters. Mapping a mount's ids needs root over the filesystem, which the guest must
//! not have; so `enter`, still real root, makes the user namespace and a detached, mapped copy of
//! every tree the guest gets (the rootfs and each bind), and only then joins the namespace. The
//! init attaches those copies, mounts `/proc` and the rest as the namespace's own root, and
//! leaves the host's tree for good with `pivot_root(2)`: a chroot alone would not hold, since
//! root inside a user namespace may call `chroot` again.

use crate::error::{Context, Error, Result};
use crate::layout::Root;
use rustix::fd::{AsRawFd, FromRawFd, OwnedFd};
use rustix::mount::{move_mount, open_tree, MoveMountFlags, OpenTreeFlags};
use serde::{Deserialize, Serialize};
use std::fs;
use std::os::unix::fs::MetadataExt;

/// The first id any container gets: above every id Android gives out (the user's number times
/// 100000 plus the app's).
pub const FIRST: u32 = 0x4000_0000;
/// The ids set aside for each container: its 65536, and one more for the app's own id when that
/// is not below 65536 (a second Android user's apps).
pub const SLOT: u32 = 0x2_0000;
/// The ids a container has.
pub const IDS: u32 = 65_536;
/// How many containers fit under the largest id.
const SLOTS: u32 = (u32::MAX - FIRST) / SLOT;
// No container's ids reach the next one's, or wrap.
const _: () = assert!(IDS < SLOT && FIRST as u64 + SLOTS as u64 * SLOT as u64 <= u32::MAX as u64);

/// The record of a container's ids, `seal.json` in its directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    slot: u32,
}

fn record_path(root: &Root) -> std::path::PathBuf {
    root.cdir.join("seal.json")
}

fn read_slot(root: &Root) -> Option<u32> {
    let text = fs::read_to_string(record_path(root)).ok()?;
    let slot = serde_json::from_str::<Record>(&text).ok()?.slot;
    (slot < SLOTS).then_some(slot)
}

/// The first id of the container's own: what it was given before, else the lowest run no other
/// container of this store has, recorded for next time.
pub fn base(root: &Root) -> Result<u32> {
    if let Some(slot) = read_slot(root) {
        return Ok(FIRST + slot * SLOT);
    }
    let taken: Vec<u32> = root.all_containers().iter().filter_map(read_slot).collect();
    let slot = (0..SLOTS)
        .find(|s| !taken.contains(s))
        .ok_or_else(|| Error::invalid("no ids left to seal another container"))?;
    let path = record_path(root);
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_string(&Record { slot })?).context(tmp.display())?;
    // The store is the app's, which must be able to delete what root adds to it.
    if let Ok(md) = fs::metadata(&root.cdir) {
        let _ = std::os::unix::fs::chown(&tmp, Some(md.uid()), Some(md.gid()));
    }
    fs::rename(&tmp, &path).context(path.display())?;
    Ok(FIRST + slot * SLOT)
}

/// A `uid_map` or `gid_map`: the container's ids, and the store owner's own id as itself when
/// the first line doesn't cover it, so that files it owns still have an owner inside.
pub fn map(base: u32, owner: u32) -> String {
    let mut m = format!("0 {base} {IDS}\n");
    if owner >= IDS {
        m.push_str(&format!("{owner} {} 1\n", base + IDS));
    }
    m
}

fn os(what: &str) -> Error {
    Error::internal(format!("{what}: {}", std::io::Error::last_os_error()))
}

/// A new user namespace with the container's ids. Real root only.
pub fn namespace(base: u32, uid: u32, gid: u32) -> Result<OwnedFd> {
    let (r, w) = rustix::pipe::pipe().map_err(|e| Error::internal(format!("pipe: {e}")))?;
    // A namespace's maps are written from outside it, so a child makes it and waits to be killed.
    // SAFETY: `enter` is single-threaded here; the child calls only async-signal-safe functions.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(os("fork"));
    }
    if pid == 0 {
        // SAFETY: as above; `_exit` never returns.
        unsafe {
            let ok = libc::unshare(libc::CLONE_NEWUSER) == 0;
            let byte = [u8::from(ok)];
            libc::write(w.as_raw_fd(), byte.as_ptr().cast(), 1);
            loop {
                libc::pause();
            }
        }
    }
    drop(w);
    let made = (|| {
        let mut byte = [0u8];
        let n = rustix::io::read(&r, &mut byte).unwrap_or(0);
        if n != 1 || byte[0] != 1 {
            return Err(Error::invalid(
                "this kernel has no user namespaces, so a container can't be sealed",
            ));
        }
        for (file, owner) in [("uid_map", uid), ("gid_map", gid)] {
            let path = format!("/proc/{pid}/{file}");
            fs::write(&path, map(base, owner)).context(&path)?;
        }
        let path = format!("/proc/{pid}/ns/user");
        Ok(OwnedFd::from(fs::File::open(&path).context(&path)?))
    })();
    // SAFETY: our own child, which only waits.
    unsafe {
        libc::kill(pid, libc::SIGKILL);
        libc::waitpid(pid, std::ptr::null_mut(), 0);
    }
    made
}

/// `struct mount_attr` for `mount_setattr(2)`.
#[repr(C)]
struct MountAttr {
    attr_set: u64,
    attr_clr: u64,
    propagation: u64,
    userns_fd: u64,
}

const MOUNT_ATTR_IDMAP: u64 = 0x0010_0000;

fn idmap(tree: &OwnedFd, namespace: &OwnedFd, recursive: bool) -> bool {
    let attr = MountAttr {
        attr_set: MOUNT_ATTR_IDMAP,
        attr_clr: 0,
        propagation: 0,
        userns_fd: namespace.as_raw_fd() as u64,
    };
    let flags = libc::AT_EMPTY_PATH | if recursive { libc::AT_RECURSIVE } else { 0 };
    // SAFETY: a valid fd, an empty C string and a `mount_attr` of the size passed.
    let r = unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            tree.as_raw_fd(),
            c"".as_ptr(),
            flags,
            &attr as *const MountAttr,
            std::mem::size_of::<MountAttr>(),
        )
    };
    r == 0
}

/// A detached copy of the mount tree at `path` for the guest, inherited by the init. `true` if
/// its ids are mapped; `false` if the filesystem can't (the guest then sees its files as
/// nobody's, and has only what their modes give everyone).
pub fn tree(path: &str, namespace: &OwnedFd) -> Result<(OwnedFd, bool)> {
    let open = |flags| {
        open_tree(
            rustix::fs::CWD,
            path,
            OpenTreeFlags::OPEN_TREE_CLONE | flags,
        )
        .map_err(|e| Error::internal(format!("open_tree {path}: {e}")))
    };
    let all = open(OpenTreeFlags::AT_RECURSIVE)?;
    if idmap(&all, namespace, true) {
        return Ok((all, true));
    }
    // A mount under it can't be mapped (or is already): the tree's own mount alone, then.
    let top = open(OpenTreeFlags::empty())?;
    if idmap(&top, namespace, false) {
        return Ok((top, true));
    }
    Ok((all, false))
}

/// Joins the namespace as its root. From here the process is nobody outside the container.
pub fn join(namespace: &OwnedFd) -> Result<()> {
    // SAFETY: plain system calls on a valid fd; single-threaded.
    unsafe {
        if libc::setns(namespace.as_raw_fd(), libc::CLONE_NEWUSER) != 0 {
            return Err(os("join the user namespace"));
        }
        if libc::setgroups(0, std::ptr::null()) != 0 {
            return Err(os("setgroups"));
        }
        if libc::setresgid(0, 0, 0) != 0 {
            return Err(os("setresgid"));
        }
        if libc::setresuid(0, 0, 0) != 0 {
            return Err(os("setresuid"));
        }
        // Changing ids clears it, and with it this process's access to its own `/proc/self/fd`.
        libc::prctl(libc::PR_SET_DUMPABLE, 1);
    }
    Ok(())
}

/// Whether [`crate::enter`] could seal the container's current deployment here, without running
/// anything in it: `{"sealed": true}`, or `false` and the `reason`. Real root only.
pub fn check(root: &Root) -> Result<serde_json::Value> {
    crate::ownership::require_root("seal-check")?;
    let id = root
        .current_id()
        .ok_or_else(|| Error::not_found("no current deployment"))?;
    let rootfs = root.deployment(&id).join("rootfs");
    let no = |reason: String| Ok(serde_json::json!({"sealed": false, "reason": reason}));
    let owner = fs::metadata(&root.path).context(root.path.display())?;
    let namespace = match namespace(base(root)?, owner.uid(), owner.gid()) {
        Ok(ns) => ns,
        Err(e) => return no(e.to_string()),
    };
    match tree(&rootfs.display().to_string(), &namespace) {
        Ok((_, true)) => {}
        Ok((_, false)) => {
            return no("this kernel or filesystem has no id-mapped mounts".into());
        }
        Err(e) => return no(e.to_string()),
    }
    // The namespaces a sealed container must have, made by the namespace's root as `enter` does.
    // SAFETY: the child calls only async-signal-safe functions and `_exit`.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(os("fork"));
    }
    if pid == 0 {
        // SAFETY: as above.
        unsafe {
            let ok = libc::setns(namespace.as_raw_fd(), libc::CLONE_NEWUSER) == 0
                && libc::unshare(libc::CLONE_NEWNS | libc::CLONE_NEWPID) == 0;
            libc::_exit(i32::from(!ok));
        }
    }
    let mut status = 0;
    // SAFETY: our own child.
    unsafe { libc::waitpid(pid, &mut status, 0) };
    if status != 0 {
        return no("this kernel has no mount or pid namespace for a sealed container".into());
    }
    Ok(serde_json::json!({"sealed": true, "base": base(root)?}))
}

/// Attaches a detached tree on the mount point `target`.
pub fn attach(tree: &OwnedFd, target: &OwnedFd) -> rustix::io::Result<()> {
    move_mount(
        tree,
        "",
        target,
        "",
        MoveMountFlags::MOVE_MOUNT_F_EMPTY_PATH | MoveMountFlags::MOVE_MOUNT_T_EMPTY_PATH,
    )
}

/// Attaches the guest's root on the current directory, which `enter` set to the rootfs while it
/// could still reach it: the working directory follows the process into a new mount namespace,
/// where a file descriptor opened before would still name the old one.
pub fn attach_root(tree: &OwnedFd) -> rustix::io::Result<()> {
    move_mount(
        tree,
        "",
        rustix::fs::CWD,
        "",
        MoveMountFlags::MOVE_MOUNT_F_EMPTY_PATH | MoveMountFlags::MOVE_MOUNT_T_EMPTY_PATH,
    )
}

/// Makes the directory `root` (a mount) the root of this mount namespace and lets go of the old
/// one, so no path leads back to the host.
pub fn pivot(root: &OwnedFd) -> Result<()> {
    rustix::process::fchdir(root).map_err(|e| Error::internal(format!("fchdir: {e}")))?;
    // SAFETY: two C strings. With both ".", the old root is stacked on the new one and the
    // lazy unmount takes it off again.
    unsafe {
        if libc::syscall(libc::SYS_pivot_root, c".".as_ptr(), c".".as_ptr()) != 0 {
            return Err(os("pivot_root"));
        }
        if libc::umount2(c".".as_ptr(), libc::MNT_DETACH) != 0 {
            return Err(os("unmount the host's root"));
        }
    }
    std::env::set_current_dir("/").context("chdir /")
}

/// An fd the parent left open for the init.
pub fn inherited(fd: i32) -> OwnedFd {
    // SAFETY: the plan names fds `enter` opened for the init and nothing else owns.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_container_gets_ids_of_its_own_and_keeps_them() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Root::new(tmp.path());
        fs::create_dir_all(store.deployments().join("x")).unwrap();
        let mut seen = vec![base(&store).unwrap()];
        assert_eq!(seen[0], FIRST);
        for name in ["dev", "scratch"] {
            let c = Root::with_container(tmp.path(), name).unwrap();
            fs::create_dir_all(&c.cdir).unwrap();
            let b = base(&c).unwrap();
            assert!(!seen.contains(&b), "{name} shares ids");
            assert_eq!(base(&c).unwrap(), b, "{name} keeps its ids");
            seen.push(b);
        }
        assert_eq!(seen, [FIRST, FIRST + SLOT, FIRST + 2 * SLOT]);
        // A removed container's ids go to the next new one; the others keep theirs.
        fs::remove_dir_all(Root::with_container(tmp.path(), "dev").unwrap().cdir).unwrap();
        let new = Root::with_container(tmp.path(), "again").unwrap();
        fs::create_dir_all(&new.cdir).unwrap();
        assert_eq!(base(&new).unwrap(), FIRST + SLOT);
        assert_eq!(base(&store).unwrap(), FIRST);
        // A record that is not one is replaced.
        fs::write(record_path(&new), "{\"slot\":4000000000}").unwrap();
        assert_eq!(base(&new).unwrap(), FIRST + SLOT);
    }

    #[test]
    fn the_map_covers_the_container_and_the_stores_owner() {
        assert_eq!(map(FIRST, 0), format!("0 {FIRST} 65536\n"));
        assert_eq!(map(FIRST, 10_234), format!("0 {FIRST} 65536\n"));
        // A second Android user's app: its id is above the container's, so it gets a line.
        assert_eq!(
            map(FIRST, 1_010_234),
            format!("0 {FIRST} 65536\n1010234 {} 1\n", FIRST + 65_536)
        );
    }
}
