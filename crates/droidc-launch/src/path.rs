//! Guest paths to host paths, and back.
//!
//! The guest sees the deployment's rootfs as `/`, with binds laid over it. The kernel sees none of
//! that, so every path a guest hands it is resolved here first: component by component in the guest's
//! namespace, following symbolic links there. An absolute link target is a guest path; the kernel would
//! read it as a host path.
//!
//! Nothing here allocates. The working buffers come from [`Scratch`], a small pool, because this runs
//! inside a signal handler on whatever stack the guest thread has.

use crate::nr;
use crate::sys::{self, raw, AT_FDCWD, ELOOP, ENAMETOOLONG, ENOENT, ENOTDIR, PATH_MAX};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, Ordering};

pub const MAX_BINDS: usize = 128;
const MAX_LINKS: usize = 40;

#[derive(Clone, Copy)]
pub struct Bind {
    pub host: &'static [u8],
    pub guest: &'static [u8],
}

/// What the launcher was started with. Paths have no trailing slash; `root` may be empty for `/`.
pub struct Cfg {
    pub root: &'static [u8],
    pub binds: [Bind; MAX_BINDS],
    pub nbinds: usize,
    /// Names of proot's link2symlink chains start with this (`.l2s.`); empty when the deployment has
    /// none.
    pub l2s_prefix: &'static [u8],
    /// Where the files behind new link2symlink chains go (proot's `PROOT_L2S_DIR`), a host directory
    /// on the tree's filesystem; empty for next to each file.
    pub l2s_dir: &'static [u8],
    /// The guest path of the program this process runs: what `/proc/self/exe` leads to. The kernel's
    /// own answer is the launcher.
    pub exe: &'static [u8],
}

impl Cfg {
    pub const fn empty() -> Cfg {
        Cfg {
            root: b"",
            binds: [Bind {
                host: b"",
                guest: b"",
            }; MAX_BINDS],
            nbinds: 0,
            l2s_prefix: b"",
            l2s_dir: b"",
            exe: b"",
        }
    }

    fn binds(&self) -> &[Bind] {
        &self.binds[..self.nbinds]
    }

    /// The bind a canonical guest path falls under: the one with the longest guest prefix.
    fn bind_for(&self, guest: &[u8]) -> Option<&Bind> {
        self.binds()
            .iter()
            .filter(|b| under(guest, b.guest))
            .max_by_key(|b| b.guest.len())
    }

    fn is_bind_point(&self, guest: &[u8]) -> bool {
        self.binds().iter().any(|b| b.guest == guest)
    }

    /// Host path of a canonical guest path (`""` is the root), NUL-terminated in `out`. Returns its
    /// length without the NUL.
    pub fn to_host(&self, guest: &[u8], out: &mut [u8]) -> Result<usize, isize> {
        let (base, rest) = match self.bind_for(guest) {
            Some(b) => (b.host, &guest[b.guest.len()..]),
            None => (self.root, guest),
        };
        let n = base.len() + rest.len();
        if n == 0 {
            out[0] = b'/';
            out[1] = 0;
            return Ok(1);
        }
        if n + 1 > out.len() {
            return Err(-ENAMETOOLONG);
        }
        out[..base.len()].copy_from_slice(base);
        out[base.len()..n].copy_from_slice(rest);
        out[n] = 0;
        Ok(n)
    }

    /// Guest path of an absolute host path, in `out` (not NUL-terminated). `None` when the host path
    /// is outside the rootfs and every bind: the guest has no name for it.
    pub fn to_guest(&self, host: &[u8], out: &mut [u8]) -> Option<usize> {
        // The root is one more bind, and the innermost of them all names the path: droidc also binds
        // the container's state directory, which holds the root itself. Of two names for one
        // directory, the root's, else the one that is not its host path: a sandbox also has the
        // guest's trees at their host paths, for the link chains that name them.
        let (base, prefix) = self
            .binds()
            .iter()
            .map(|b| (b.host, b.guest))
            .chain(core::iter::once((self.root, &b""[..])))
            .filter(|(h, _)| under(host, h))
            .max_by_key(|(h, g)| (h.len(), g != h))?;
        let rest = &host[base.len()..];
        let n = prefix.len() + rest.len();
        if n > out.len() {
            return None;
        }
        out[..prefix.len()].copy_from_slice(prefix);
        out[prefix.len()..n].copy_from_slice(rest);
        if n == 0 {
            out[0] = b'/';
            return Some(1);
        }
        Some(n)
    }

    /// Whether a symlink with this target is a name of a link2symlink chain (see `l2s.rs`).
    pub fn is_l2s(&self, target: &[u8]) -> bool {
        if self.l2s_prefix.is_empty() || target.first() != Some(&b'/') {
            return false;
        }
        let name = target.rsplit(|&c| c == b'/').next().unwrap_or(b"");
        name.starts_with(b".l2s.") || name.starts_with(b".proot.l2s.")
    }
}

/// The middle of `/proc/<who>/exe`, when `guest` has that shape.
fn proc_exe(guest: &[u8]) -> Option<&[u8]> {
    guest.strip_prefix(b"/proc/")?.strip_suffix(b"/exe")
}

/// `guest` is this process's `/proc/<pid>/exe`, by any of its names.
pub fn is_self_exe(guest: &[u8]) -> bool {
    let Some(who) = proc_exe(guest) else {
        return false;
    };
    if who == b"self" || who == b"thread-self" {
        return true;
    }
    // SAFETY: getpid takes no arguments.
    let pid = unsafe { raw(nr::GETPID, [0; 6]) } as usize;
    let mut digits = [0u8; 20];
    who == sys::utoa(pid, &mut digits)
}

/// One of procfs's links that are not text: the kernel jumps straight to the object (a descriptor's
/// file, a working directory), and what `readlink` prints for it is a host path or no path at all
/// (`pipe:[42]`). The walk leaves these to the kernel.
pub fn is_magic(guest: &[u8]) -> bool {
    let Some(rest) = guest.strip_prefix(b"/proc/") else {
        return false;
    };
    let mut parts = rest.rsplit(|&c| c == b'/');
    let (Some(name), Some(parent)) = (parts.next(), parts.next()) else {
        return false;
    };
    matches!(name, b"cwd" | b"root" | b"exe") || matches!(parent, b"fd" | b"ns" | b"map_files")
}

/// `path` is `dir` itself or below it. An empty `dir` is the root, which everything is under.
fn under(path: &[u8], dir: &[u8]) -> bool {
    path.starts_with(dir) && (path.len() == dir.len() || path[dir.len()] == b'/' || dir.is_empty())
}

/// Working buffers for one resolution.
pub struct Scratch {
    /// The canonical guest path so far, without a trailing slash; empty for `/`.
    pub g: [u8; PATH_MAX],
    pub glen: usize,
    rest: [u8; PATH_MAX],
    link: [u8; PATH_MAX],
    pub host: [u8; PATH_MAX + 256],
    pub host2: [u8; PATH_MAX + 256],
}

const SLOTS: usize = 8;

struct Pool {
    slots: [UnsafeCell<Scratch>; SLOTS],
    busy: [AtomicBool; SLOTS],
}

// SAFETY: a slot is only reached through `Slot`, which owns it while its flag is set.
unsafe impl Sync for Pool {}

const fn blank() -> UnsafeCell<Scratch> {
    UnsafeCell::new(Scratch {
        g: [0; PATH_MAX],
        glen: 0,
        rest: [0; PATH_MAX],
        link: [0; PATH_MAX],
        host: [0; PATH_MAX + 256],
        host2: [0; PATH_MAX + 256],
    })
}

static POOL: Pool = Pool {
    slots: [
        blank(),
        blank(),
        blank(),
        blank(),
        blank(),
        blank(),
        blank(),
        blank(),
    ],
    busy: [const { AtomicBool::new(false) }; SLOTS],
};

/// A [`Scratch`] taken from the pool, or mapped when every slot is busy (eight threads inside the
/// handler at once, or handlers nested that deep).
pub struct Slot {
    ptr: *mut Scratch,
    index: usize,
}

impl Slot {
    pub fn take() -> Result<Slot, isize> {
        for (index, busy) in POOL.busy.iter().enumerate() {
            if !busy.swap(true, Ordering::Acquire) {
                return Ok(Slot {
                    ptr: POOL.slots[index].get(),
                    index,
                });
            }
        }
        // SAFETY: an anonymous private mapping.
        let p = unsafe {
            raw(
                nr::MMAP,
                [0, core::mem::size_of::<Scratch>(), 3, 0x22, usize::MAX, 0],
            )
        };
        if p < 0 {
            return Err(-sys::ENOMEM);
        }
        Ok(Slot {
            ptr: p as *mut Scratch,
            index: SLOTS,
        })
    }
}

impl core::ops::Deref for Slot {
    type Target = Scratch;
    fn deref(&self) -> &Scratch {
        // SAFETY: this `Slot` owns the buffer.
        unsafe { &*self.ptr }
    }
}

impl core::ops::DerefMut for Slot {
    fn deref_mut(&mut self) -> &mut Scratch {
        // SAFETY: this `Slot` owns the buffer.
        unsafe { &mut *self.ptr }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if self.index < SLOTS {
            POOL.busy[self.index].store(false, Ordering::Release);
        } else {
            // SAFETY: the mapping `take` made.
            unsafe {
                raw(
                    nr::MUNMAP,
                    [
                        self.ptr as usize,
                        core::mem::size_of::<Scratch>(),
                        0,
                        0,
                        0,
                        0,
                    ],
                )
            };
        }
    }
}

/// How the last component is treated.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Last {
    /// Follow a link there, as `stat` does.
    Follow,
    /// Name the object without following, as `lstat` does. A link2symlink name still leads to its
    /// data file: to the guest it is a regular file.
    NoFollow,
    /// Name the directory entry itself, as `unlink` and `rename` do.
    Entry,
}

/// Where a guest path leads.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Resolved {
    /// Directory descriptor to pass to the kernel with `Scratch::host`: `AT_FDCWD` for an absolute
    /// host path, or the guest's own descriptor when the path is passed through unchanged.
    pub dirfd: isize,
    /// Length of the host path in `Scratch::host`, without its NUL.
    pub len: usize,
    /// The last component was a link2symlink name: `host` is its data file, not the name.
    pub l2s: bool,
}

fn readlink(host: &[u8], out: &mut [u8]) -> isize {
    // SAFETY: `host` is NUL-terminated by `to_host`; `out` is writable for its length.
    unsafe {
        raw(
            nr::READLINKAT,
            [
                AT_FDCWD as usize,
                host.as_ptr() as usize,
                out.as_mut_ptr() as usize,
                out.len(),
                0,
                0,
            ],
        )
    }
}

/// The guest path a relative path starts from: the working directory, or what `dirfd` is open on.
/// `None` when the guest has no name for that directory.
fn start_dir(cfg: &Cfg, sc: &mut Scratch, dirfd: isize) -> Option<()> {
    let n = if dirfd == AT_FDCWD {
        // SAFETY: a buffer of that length. The result counts the NUL.
        let n = unsafe {
            raw(
                nr::GETCWD,
                [sc.link.as_mut_ptr() as usize, sc.link.len(), 0, 0, 0, 0],
            )
        };
        if n <= 1 {
            return None;
        }
        n as usize - 1
    } else {
        let mut name = *b"/proc/self/fd/\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";
        let mut digits = [0u8; 20];
        let d = sys::utoa(usize::try_from(dirfd).ok()?, &mut digits);
        name[14..14 + d.len()].copy_from_slice(d);
        let n = readlink(&name, &mut sc.link);
        if n <= 0 {
            return None;
        }
        n as usize
    };
    if sc.link[0] != b'/' {
        return None; // "(unreachable)/…", or a descriptor that is not a directory
    }
    let (link, g) = (&sc.link[..n], &mut sc.g);
    let len = cfg.to_guest(link, g)?;
    sc.glen = if g[..len] == *b"/" { 0 } else { len };
    Some(())
}

/// Resolves `path` (no NUL) as the guest means it. The host path is left NUL-terminated in
/// `sc.host`, and the canonical guest path in `sc.g[..sc.glen]`.
pub fn resolve(
    cfg: &Cfg,
    sc: &mut Scratch,
    dirfd: isize,
    path: &[u8],
    last: Last,
) -> Result<Resolved, isize> {
    if path.is_empty() {
        return Err(-ENOENT);
    }
    if path.len() >= PATH_MAX {
        return Err(-ENAMETOOLONG);
    }
    if path[0] == b'/' {
        sc.glen = 0;
    } else if start_dir(cfg, sc, dirfd).is_none() {
        // A directory outside the guest's tree: the kernel resolves the path as given.
        sc.host[..path.len()].copy_from_slice(path);
        sc.host[path.len()] = 0;
        sc.glen = 0;
        return Ok(Resolved {
            dirfd,
            len: path.len(),
            l2s: false,
        });
    }
    sc.rest[..path.len()].copy_from_slice(path);
    let (mut pos, mut end) = (0, path.len());
    let mut links = 0;
    let trailing_slash = path[path.len() - 1] == b'/';
    loop {
        while pos < end && sc.rest[pos] == b'/' {
            pos += 1;
        }
        if pos == end {
            break;
        }
        let start = pos;
        while pos < end && sc.rest[pos] != b'/' {
            pos += 1;
        }
        let comp = &sc.rest[start..pos];
        if comp == b"." {
            continue;
        }
        if comp == b".." {
            while sc.glen > 0 {
                sc.glen -= 1;
                if sc.g[sc.glen] == b'/' {
                    break;
                }
            }
            continue;
        }
        let before = sc.glen;
        if sc.glen + 1 + comp.len() >= PATH_MAX {
            return Err(-ENAMETOOLONG);
        }
        sc.g[sc.glen] = b'/';
        sc.g[sc.glen + 1..sc.glen + 1 + comp.len()].copy_from_slice(comp);
        sc.glen += 1 + comp.len();
        let is_last = sc.rest[pos..end].iter().all(|&c| c == b'/');
        if (is_last && last == Last::Entry && !trailing_slash)
            || cfg.is_bind_point(&sc.g[..sc.glen])
        {
            continue;
        }
        let n = if !cfg.exe.is_empty() && is_self_exe(&sc.g[..sc.glen]) {
            sc.link[..cfg.exe.len()].copy_from_slice(cfg.exe);
            cfg.exe.len() as isize
        } else if is_magic(&sc.g[..sc.glen]) {
            0
        } else {
            let hlen = cfg.to_host(&sc.g[..sc.glen], &mut sc.host)?;
            readlink(&sc.host[..=hlen], &mut sc.link)
        };
        if n <= 0 {
            continue; // not a link, or missing: the call itself reports what is wrong
        }
        let n = n as usize;
        if cfg.is_l2s(&sc.link[..n]) {
            if !is_last {
                return Err(-ENOTDIR);
            }
            // name -> intermediate -> data file, both absolute host paths (see droidc's link.rs).
            sc.host[..n].copy_from_slice(&sc.link[..n]);
            sc.host[n] = 0;
            let m = readlink(&sc.host[..=n], &mut sc.link);
            if m <= 0 || m as usize >= sc.host.len() {
                return Err(-ENOENT);
            }
            let m = m as usize;
            sc.host[..m].copy_from_slice(&sc.link[..m]);
            sc.host[m] = 0;
            return Ok(Resolved {
                dirfd: AT_FDCWD,
                len: m,
                l2s: true,
            });
        }
        if is_last && last != Last::Follow && !trailing_slash {
            continue;
        }
        links += 1;
        if links > MAX_LINKS {
            return Err(-ELOOP);
        }
        // The rest of the path now follows the link's target.
        let remaining = end - pos;
        if n + remaining >= PATH_MAX {
            return Err(-ENAMETOOLONG);
        }
        sc.rest.copy_within(pos..end, n);
        sc.rest[..n].copy_from_slice(&sc.link[..n]);
        pos = 0;
        end = n + remaining;
        sc.glen = if sc.link[0] == b'/' { 0 } else { before };
    }
    let mut len = cfg.to_host(&sc.g[..sc.glen], &mut sc.host)?;
    if trailing_slash && sc.host[len - 1] != b'/' {
        sc.host[len] = b'/';
        sc.host[len + 1] = 0;
        len += 1;
    }
    Ok(Resolved {
        dirfd: AT_FDCWD,
        len,
        l2s: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::prelude::rust_2021::*;
    use std::{format, fs, vec};

    fn leak(p: &Path) -> &'static [u8] {
        Box::leak(p.as_os_str().as_bytes().to_vec().into_boxed_slice())
    }

    struct Tree {
        dir: std::path::PathBuf,
        cfg: Cfg,
    }

    /// A rootfs with the links a bootc image has, and one bind.
    fn tree(name: &str) -> Tree {
        let dir = std::env::temp_dir().join(format!("droidc-launch-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("rootfs");
        for d in ["usr/bin", "usr/lib64", "etc/alternatives", "var/home"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        fs::create_dir_all(dir.join("bound/sub")).unwrap();
        fs::write(root.join("usr/bin/tool"), "tool").unwrap();
        fs::write(dir.join("bound/sub/file"), "bound").unwrap();
        let link =
            |target: &str, at: &str| std::os::unix::fs::symlink(target, root.join(at)).unwrap();
        link("usr/bin", "bin"); // relative
        link("/usr/bin/tool", "etc/alternatives/tool"); // absolute: a guest path
        link("/etc/alternatives/tool", "usr/bin/alt"); // a chain of two
        link("var/home", "home"); // a bind sits on this name
        link("loop2", "loop1");
        link("loop1", "loop2");
        link("../../etc", "usr/bin/up");
        let mut cfg = Cfg::empty();
        cfg.root = leak(&root);
        cfg.binds[0] = Bind {
            host: leak(&dir.join("bound")),
            guest: b"/home",
        };
        cfg.nbinds = 1;
        Tree { dir, cfg }
    }

    fn go(t: &Tree, path: &str, last: Last) -> Result<(String, String), isize> {
        let mut sc = Slot::take().unwrap();
        let r = resolve(&t.cfg, &mut sc, AT_FDCWD, path.as_bytes(), last)?;
        let host = String::from_utf8(sc.host[..r.len].to_vec()).unwrap();
        let host = host
            .strip_prefix(t.dir.to_str().unwrap())
            .unwrap_or(&host)
            .to_string();
        Ok((host, String::from_utf8(sc.g[..sc.glen].to_vec()).unwrap()))
    }

    #[test]
    fn plain_paths_land_in_the_rootfs() {
        let t = tree("plain");
        assert_eq!(
            go(&t, "/usr/bin/tool", Last::Follow).unwrap(),
            ("/rootfs/usr/bin/tool".into(), "/usr/bin/tool".into())
        );
        assert_eq!(
            go(&t, "/", Last::Follow).unwrap(),
            ("/rootfs/".into(), "".into())
        );
        assert_eq!(
            go(&t, "//usr/./bin/../bin/tool", Last::Follow).unwrap().1,
            "/usr/bin/tool"
        );
        assert_eq!(
            go(&t, "/../../usr", Last::Follow).unwrap().0,
            "/rootfs/usr",
            "`..` stops at the guest's root"
        );
        assert_eq!(
            go(&t, "/usr/bin/missing", Last::Follow).unwrap().0,
            "/rootfs/usr/bin/missing"
        );
        assert_eq!(
            go(&t, "/usr/bin/", Last::Follow).unwrap().0,
            "/rootfs/usr/bin/"
        );
    }

    #[test]
    fn links_are_followed_in_the_guest() {
        let t = tree("links");
        assert_eq!(
            go(&t, "/bin/tool", Last::Follow).unwrap().0,
            "/rootfs/usr/bin/tool"
        );
        // The kernel would look for /usr/bin/tool on the host.
        assert_eq!(
            go(&t, "/etc/alternatives/tool", Last::Follow).unwrap().0,
            "/rootfs/usr/bin/tool"
        );
        assert_eq!(
            go(&t, "/bin/alt", Last::Follow).unwrap().0,
            "/rootfs/usr/bin/tool"
        );
        assert_eq!(
            go(&t, "/bin/up/alternatives/tool", Last::Follow).unwrap().1,
            "/usr/bin/tool"
        );
        assert_eq!(go(&t, "/loop1", Last::Follow), Err(-ELOOP));
    }

    #[test]
    fn the_last_component_is_followed_only_when_asked() {
        let t = tree("last");
        assert_eq!(
            go(&t, "/bin/alt", Last::NoFollow).unwrap().0,
            "/rootfs/usr/bin/alt"
        );
        assert_eq!(
            go(&t, "/bin/alt", Last::Entry).unwrap().0,
            "/rootfs/usr/bin/alt"
        );
        assert_eq!(go(&t, "/bin", Last::NoFollow).unwrap().0, "/rootfs/bin");
        assert_eq!(
            go(&t, "/bin/", Last::NoFollow).unwrap().0,
            "/rootfs/usr/bin/",
            "a trailing slash follows"
        );
    }

    #[test]
    fn a_bind_wins_over_what_the_rootfs_has_there() {
        let t = tree("bind");
        assert_eq!(
            go(&t, "/home/sub/file", Last::Follow).unwrap(),
            ("/bound/sub/file".into(), "/home/sub/file".into())
        );
        assert_eq!(go(&t, "/home", Last::Follow).unwrap().0, "/bound");
        assert_eq!(
            go(&t, "/home/sub/../../usr", Last::Follow).unwrap().0,
            "/rootfs/usr",
            "`..` leaves the bind"
        );
        assert_eq!(
            go(&t, "/homework", Last::Follow).unwrap().0,
            "/rootfs/homework"
        );
    }

    #[test]
    fn host_paths_map_back() {
        let t = tree("back");
        let mut out = [0u8; PATH_MAX];
        let back = |host: std::path::PathBuf, out: &mut [u8]| {
            t.cfg
                .to_guest(host.as_os_str().as_bytes(), out)
                .map(|n| String::from_utf8(out[..n].to_vec()).unwrap())
        };
        assert_eq!(
            back(t.dir.join("rootfs/usr/bin"), &mut out).unwrap(),
            "/usr/bin"
        );
        assert_eq!(back(t.dir.join("rootfs"), &mut out).unwrap(), "/");
        assert_eq!(
            back(t.dir.join("bound/sub"), &mut out).unwrap(),
            "/home/sub"
        );
        assert_eq!(back(t.dir.join("elsewhere"), &mut out), None);
        assert_eq!(back(t.dir.join("rootfs-other"), &mut out), None);
    }

    #[test]
    fn relative_paths_start_from_the_descriptor() {
        let t = tree("relative");
        let dir = fs::File::open(t.dir.join("rootfs/usr/bin")).unwrap();
        let fd = std::os::fd::AsRawFd::as_raw_fd(&dir) as isize;
        let mut sc = Slot::take().unwrap();
        let r = resolve(&t.cfg, &mut sc, fd, b"../lib64", Last::Follow).unwrap();
        assert_eq!(r.dirfd, AT_FDCWD);
        assert!(sc.host[..r.len].ends_with(b"/rootfs/usr/lib64"));
        assert_eq!(&sc.g[..sc.glen], b"/usr/lib64");
        // An absolute link reached through the descriptor is still a guest path.
        let r = resolve(&t.cfg, &mut sc, fd, b"alt", Last::Follow).unwrap();
        assert!(sc.host[..r.len].ends_with(b"/rootfs/usr/bin/tool"));
        // A directory the guest has no name for: the path goes to the kernel as it is.
        let outside = fs::File::open(&t.dir).unwrap();
        let fd = std::os::fd::AsRawFd::as_raw_fd(&outside) as isize;
        let r = resolve(&t.cfg, &mut sc, fd, b"bound/sub", Last::Follow).unwrap();
        assert_eq!((r.dirfd, &sc.host[..r.len]), (fd, &b"bound/sub"[..]));
    }

    #[test]
    fn a_link2symlink_name_is_its_data_file() {
        let mut t = tree("l2s");
        let bin = t.dir.join("rootfs/usr/bin");
        let (inter, data) = (bin.join(".l2s.real0001"), bin.join(".l2s.real0001.0002"));
        fs::write(&data, "data").unwrap();
        std::os::unix::fs::symlink(&data, &inter).unwrap();
        std::os::unix::fs::symlink(&inter, bin.join("real")).unwrap();
        std::os::unix::fs::symlink(&inter, bin.join("other")).unwrap();
        t.cfg.l2s_prefix = b".l2s.";
        for last in [Last::Follow, Last::NoFollow] {
            let mut sc = Slot::take().unwrap();
            let r = resolve(&t.cfg, &mut sc, AT_FDCWD, b"/bin/other", last).unwrap();
            assert!(r.l2s);
            assert_eq!(&sc.host[..r.len], data.as_os_str().as_bytes());
        }
        assert_eq!(
            go(&t, "/bin/other", Last::Entry).unwrap().0,
            "/rootfs/usr/bin/other"
        );
        assert_eq!(go(&t, "/bin/other/x", Last::Follow), Err(-ENOTDIR));
    }

    #[test]
    fn procfs_links_are_left_to_the_kernel_except_the_program() {
        let mut t = tree("proc");
        t.cfg.exe = b"/usr/bin/tool";
        // No bind for /proc here, so the host paths land in the rootfs; the guest side is what matters.
        assert_eq!(
            go(&t, "/proc/self/exe", Last::Follow).unwrap().1,
            "/usr/bin/tool"
        );
        assert_eq!(
            go(
                &t,
                &format!("/proc/{}/exe", std::process::id()),
                Last::Follow
            )
            .unwrap()
            .1,
            "/usr/bin/tool"
        );
        assert_eq!(
            go(&t, "/proc/1/exe", Last::Follow).unwrap().1,
            "/proc/1/exe"
        );
        assert_eq!(
            go(&t, "/proc/self/exe", Last::NoFollow).unwrap().1,
            "/proc/self/exe"
        );
        assert!(is_self_exe(b"/proc/thread-self/exe") && !is_self_exe(b"/proc/self/exe/x"));
        for magic in [
            "/proc/self/fd/7",
            "/proc/9/cwd",
            "/proc/self/task/3/fd/0",
            "/proc/self/ns/mnt",
            "/proc/self/root",
        ] {
            assert!(is_magic(magic.as_bytes()), "{magic}");
            assert_eq!(
                go(&t, &format!("{magic}/below"), Last::Follow).unwrap().1,
                format!("{magic}/below")
            );
        }
        for plain in [
            "/proc/self",
            "/proc/self/fd",
            "/proc/self/status",
            "/home/fd/3",
            "/proc/cwd",
        ] {
            assert!(!is_magic(plain.as_bytes()), "{plain}");
        }
    }

    #[test]
    fn the_pool_hands_out_distinct_buffers() {
        let slots: Vec<Slot> = (0..SLOTS + 2).map(|_| Slot::take().unwrap()).collect();
        let mut seen = vec![];
        for s in &slots {
            assert!(!seen.contains(&s.ptr));
            seen.push(s.ptr);
        }
    }
}
