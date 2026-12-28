//! What the launcher does for each system call it answers.
//!
//! [`dispatch`] is reached two ways: from the SIGSYS handler, for a call a seccomp filter trapped, and
//! straight from the preloaded hook, which saves the trap for the calls libc makes most. Either way it
//! runs on a guest thread, possibly inside a signal handler, so it allocates nothing and takes no
//! locks.

use crate::lift;
use crate::nr;
use crate::path::{is_self_exe, resolve, Cfg, Last, Resolved, Slot};
use crate::sys::*;
use core::cell::UnsafeCell;

/// Process-wide state, written once in `start` before the guest runs and the handler is installed.
pub struct State {
    pub cfg: Cfg,
    /// The app's uid and gid, and what the guest is told instead (`-0`, `-i`).
    pub real: [u32; 2],
    pub fake: Option<[u32; 2]>,
    /// The launcher's own host path, and the options to pass when a guest `execve`s: all of them
    /// packed into the one argument of `--opts` (see `start.rs`), so the handler copies no list.
    pub self_path: *const u8,
    pub opts: *const u8,
    /// The guest's own SIGSYS action, as it would be in the kernel: handler, flags, restorer, mask.
    pub guest_sigsys: [usize; 4],
    pub trace: bool,
}

pub struct Global(UnsafeCell<State>);
// SAFETY: written before any guest thread exists; `guest_sigsys` is word-sized stores of a value the
// guest itself races on if it races.
unsafe impl Sync for Global {}

pub static STATE: Global = Global(UnsafeCell::new(State {
    cfg: Cfg::empty(),
    real: [0; 2],
    fake: None,
    self_path: core::ptr::null(),
    opts: core::ptr::null(),
    guest_sigsys: [0; 4],
    trace: false,
}));

pub fn state() -> &'static mut State {
    // SAFETY: see `Global`.
    unsafe { &mut *STATE.0.get() }
}

const EFAULT: isize = 14;

/// An empty path names no file, or with `AT_EMPTY_PATH` (implied for `readlinkat`) the descriptor's
/// own. Either way there is nothing to translate and the kernel knows which it is.
unsafe fn is_empty(path: usize) -> bool {
    // SAFETY: the guest passed it to the kernel as a string.
    path != 0 && unsafe { *(path as *const u8) } == 0
}

/// A guest path argument, resolved. The slot keeps the host path alive.
unsafe fn at(dirfd: usize, path: usize, last: Last) -> Result<(Slot, Resolved), isize> {
    if path == 0 {
        return Err(-EFAULT);
    }
    // SAFETY: the guest passed it to the kernel as a string.
    let path = unsafe { cstr(path as *const u8) }.ok_or(-ENAMETOOLONG)?;
    let mut sc = Slot::take()?;
    let r = resolve(&state().cfg, &mut sc, dirfd as i32 as isize, path, last)?;
    Ok((sc, r))
}

/// Runs `nr` on a resolved path, which is in `a` already. Refused to a guest that is root, it runs
/// once more with the owner's permissions on the file and its directory (see `lift.rs`).
unsafe fn on_path(nr: usize, a: [usize; 6], host: &mut [u8], res: &Resolved) -> isize {
    // SAFETY: the arguments are the guest's, with only the path replaced.
    let r = unsafe { raw(nr, a) };
    if r != -EACCES || res.dirfd != AT_FDCWD || !lift::plays_root() {
        return r;
    }
    let _parent = lift::parent(host);
    let _itself = lift::itself(host);
    // SAFETY: as above; the path is as it was.
    unsafe { raw(nr, a) }
}

/// Runs `nr` with the directory descriptor at `a[d]` and the path at `a[d + 1]` resolved.
unsafe fn with_at(nr: usize, mut a: [usize; 6], d: usize, last: Last) -> isize {
    // SAFETY: throughout, the arguments are the guest's, with only the path replaced.
    if unsafe { is_empty(a[d + 1]) } {
        return unsafe { raw(nr, a) };
    }
    match unsafe { at(a[d], a[d + 1], last) } {
        Err(e) => e,
        Ok((mut sc, r)) => {
            a[d] = r.dirfd as usize;
            a[d + 1] = sc.host.as_ptr() as usize;
            // SAFETY: as above.
            unsafe { on_path(nr, a, &mut sc.host, &r) }
        }
    }
}

/// Runs `nr`, whose first argument is a path and which has no directory descriptor.
unsafe fn with_path(nr: usize, mut a: [usize; 6], last: Last) -> isize {
    // SAFETY: the arguments are the guest's, with only the path replaced.
    match unsafe { at(AT_FDCWD as usize, a[0], last) } {
        Err(e) => e,
        Ok((mut sc, r)) => {
            a[0] = sc.host.as_ptr() as usize;
            // SAFETY: as above.
            unsafe { on_path(nr, a, &mut sc.host, &r) }
        }
    }
}

fn follow_unless(flags: usize, bit: usize) -> Last {
    if flags & bit != 0 {
        Last::NoFollow
    } else {
        Last::Follow
    }
}

// Offsets of the fields the guest's identity changes.
#[cfg(target_arch = "x86_64")]
const STAT: (usize, usize, usize, bool) = (16, 28, 32, true); // st_nlink (u64), st_uid, st_gid
#[cfg(target_arch = "aarch64")]
const STAT: (usize, usize, usize, bool) = (20, 24, 28, false); // st_nlink (u32), st_uid, st_gid
const STATX: (usize, usize, usize, bool) = (16, 20, 24, false); // stx_nlink, stx_uid, stx_gid

/// Shows the guest the owner it expects: files the app owns belong to the guest's user.
unsafe fn fix_stat(buf: usize, layout: (usize, usize, usize, bool), nlink: Option<u32>) {
    let (nlink_at, uid_at, gid_at, wide) = layout;
    let st = state();
    // SAFETY: `buf` is the stat buffer the kernel just filled.
    unsafe {
        if let Some(fake) = st.fake {
            for (at, i) in [(uid_at, 0), (gid_at, 1)] {
                let p = (buf + at) as *mut u32;
                if p.read_unaligned() == st.real[i] {
                    p.write_unaligned(fake[i]);
                }
            }
        }
        if let Some(n) = nlink {
            if wide {
                ((buf + nlink_at) as *mut u64).write_unaligned(u64::from(n));
            } else {
                ((buf + nlink_at) as *mut u32).write_unaligned(n);
            }
        }
    }
}

unsafe fn stat_at(
    nr: usize,
    mut a: [usize; 6],
    buf: usize,
    layout: (usize, usize, usize, bool),
) -> isize {
    // SAFETY: throughout, the arguments are the guest's with only the path replaced.
    unsafe {
        let empty = a[1] == 0 || *(a[1] as *const u8) == 0;
        if empty {
            let r = raw(nr, a); // fstat by another name
            if r == 0 {
                fix_stat(buf, layout, None);
            }
            return r;
        }
        let (sc, res) = match at(
            a[0],
            a[1],
            follow_unless(a[if nr == nr::STATX { 2 } else { 3 }], AT_SYMLINK_NOFOLLOW),
        ) {
            Ok(v) => v,
            Err(e) => return e,
        };
        a[0] = res.dirfd as usize;
        a[1] = sc.host.as_ptr() as usize;
        let r = raw(nr, a);
        if r == 0 {
            fix_stat(
                buf,
                layout,
                if res.l2s {
                    crate::l2s::count(&sc.host[..res.len])
                } else {
                    None
                },
            );
        }
        r
    }
}

unsafe fn readlink_at(a: [usize; 6]) -> isize {
    // SAFETY: the arguments are the guest's; the buffer is the guest's for `a[3]` bytes.
    unsafe {
        if is_empty(a[1]) {
            return raw(nr::READLINKAT, a);
        }
        let (mut sc, res) = match at(a[0], a[1], Last::NoFollow) {
            Ok(v) => v,
            Err(e) => return e,
        };
        if res.l2s {
            return -EINVAL; // a regular file, to the guest
        }
        let out = core::slice::from_raw_parts_mut(a[2] as *mut u8, a[3]);
        let cfg = &state().cfg;
        if !cfg.exe.is_empty() && is_self_exe(&sc.g[..sc.glen]) {
            let n = cfg.exe.len().min(out.len());
            out[..n].copy_from_slice(&cfg.exe[..n]);
            return n as isize;
        }
        let in_proc = sc.g[..sc.glen].starts_with(b"/proc/");
        let sc = &mut *sc;
        let n = raw(
            nr::READLINKAT,
            [
                res.dirfd as usize,
                sc.host.as_ptr() as usize,
                sc.host2.as_mut_ptr() as usize,
                PATH_MAX,
                0,
                0,
            ],
        );
        if n <= 0 {
            return n;
        }
        let mut text = &sc.host2[..n as usize];
        if in_proc && text[0] == b'/' {
            // A descriptor's file or a working directory: the kernel prints the host path.
            if let Some(len) = cfg.to_guest(text, &mut sc.host) {
                text = &sc.host[..len];
            }
        }
        let n = text.len().min(out.len());
        out[..n].copy_from_slice(&text[..n]);
        n as isize
    }
}

unsafe fn getcwd(buf: usize, size: usize) -> isize {
    let mut sc = match Slot::take() {
        Ok(s) => s,
        Err(e) => return e,
    };
    let sc = &mut *sc;
    // SAFETY: our own buffer, then the guest's for `size` bytes.
    unsafe {
        let n = raw(
            nr::GETCWD,
            [sc.host.as_mut_ptr() as usize, PATH_MAX, 0, 0, 0, 0],
        );
        if n <= 0 {
            return n;
        }
        let host = &sc.host[..n as usize - 1];
        let guest = match state().cfg.to_guest(host, &mut sc.host2) {
            Some(len) => &sc.host2[..len],
            None => host,
        };
        if guest.len() + 1 > size {
            return -ERANGE;
        }
        let out = core::slice::from_raw_parts_mut(buf as *mut u8, guest.len() + 1);
        out[..guest.len()].copy_from_slice(guest);
        out[guest.len()] = 0;
        guest.len() as isize + 1
    }
}

/// `bind`, `connect` and `sendto` on a Unix socket name a file. `addr` and `len` are at `a[i]` and
/// `a[i + 1]`.
unsafe fn socket_path(nr: usize, mut a: [usize; 6], i: usize, last: Last) -> isize {
    const AF_UNIX: u16 = 1;
    const SUN_PATH: usize = 108;
    // SAFETY: the address is readable for `len` bytes, or the kernel would have refused it.
    unsafe {
        let (addr, len) = (a[i] as *const u8, a[i + 1]);
        if addr.is_null()
            || !(3..=2 + SUN_PATH).contains(&len)
            || (addr as *const u16).read_unaligned() != AF_UNIX
            || *addr.add(2) == 0
        {
            return raw(nr, a); // another family, or an abstract name
        }
        let name = core::slice::from_raw_parts(addr.add(2), len - 2);
        let name = &name[..name.iter().position(|&c| c == 0).unwrap_or(name.len())];
        let mut sc = match Slot::take() {
            Ok(s) => s,
            Err(e) => return e,
        };
        let res = match resolve(&state().cfg, &mut sc, AT_FDCWD, name, last) {
            Ok(r) => r,
            Err(e) => return e,
        };
        let mut sun = [0u8; 2 + SUN_PATH];
        sun[..2].copy_from_slice(&AF_UNIX.to_ne_bytes());
        let mut dirfd = -1;
        let sc = &mut *sc;
        let host = &sc.host[..res.len];
        let used = if host.len() < SUN_PATH {
            sun[2..2 + host.len()].copy_from_slice(host);
            host.len()
        } else {
            // The host path is longer than a socket address holds. Name the file through a
            // descriptor on its directory instead.
            let slash = host.iter().rposition(|&c| c == b'/').unwrap_or(0);
            let (dir, base) = (&mut sc.host2, &host[slash..]);
            dir[..slash].copy_from_slice(&host[..slash]);
            dir[slash] = 0;
            dirfd = raw(
                nr::OPENAT,
                [
                    AT_FDCWD as usize,
                    dir.as_ptr() as usize,
                    O_PATH | O_DIRECTORY | O_CLOEXEC,
                    0,
                    0,
                    0,
                ],
            );
            if dirfd < 0 {
                return dirfd;
            }
            let mut digits = [0u8; 20];
            let d = utoa(dirfd as usize, &mut digits);
            let prefix = b"/proc/self/fd/";
            let total = prefix.len() + d.len() + base.len();
            if total >= SUN_PATH {
                raw(nr::CLOSE, [dirfd as usize, 0, 0, 0, 0, 0]);
                return -ENAMETOOLONG;
            }
            sun[2..2 + prefix.len()].copy_from_slice(prefix);
            sun[2 + prefix.len()..2 + prefix.len() + d.len()].copy_from_slice(d);
            sun[2 + prefix.len() + d.len()..2 + total].copy_from_slice(base);
            total
        };
        a[i] = sun.as_ptr() as usize;
        a[i + 1] = 2 + used + 1;
        let r = raw(nr, a);
        if dirfd >= 0 {
            raw(nr::CLOSE, [dirfd as usize, 0, 0, 0, 0, 0]);
        }
        r
    }
}

/// `execve`: the kernel will not run a file in app storage, and would not know the guest's paths
/// anyway. The launcher runs itself again with its options and the guest's program.
///
/// This runs in the SIGSYS handler, which is on the guest's alternate signal stack when it has one.
/// Rust programs do, of 8 KB, and the kernel's own signal frame takes up to half of that on a
/// machine with AVX-512. So nothing large is kept on the stack here: an argument list too long for
/// a small array, or a path that has to be rewritten, goes in a mapping instead.
unsafe fn exec(dirfd: usize, path: usize, argv: usize, envp: usize) -> isize {
    const S_IFMT: u32 = 0o170000;
    const S_IFREG: u32 = 0o100000;
    let st = state();
    // SAFETY: the pointers are the guest's execve arguments.
    unsafe {
        let mut program = path;
        let mut canon = 0isize;
        {
            // The checks execve itself would make, so a shell's PATH search and its fallback for
            // scripts without a `#!` line see the errors they expect.
            let (sc, res) = match at(dirfd, path, Last::Follow) {
                Ok(v) => v,
                Err(e) => return e,
            };
            let fd = raw(
                nr::OPENAT,
                [
                    res.dirfd as usize,
                    sc.host.as_ptr() as usize,
                    O_CLOEXEC,
                    0,
                    0,
                    0,
                ],
            );
            if fd < 0 {
                return fd;
            }
            let mut stx = [0u8; 256];
            let mut head = [0u8; 4];
            let r = raw(
                nr::STATX,
                [
                    fd as usize,
                    c"".as_ptr() as usize,
                    AT_EMPTY_PATH,
                    0x7ff,
                    stx.as_mut_ptr() as usize,
                    0,
                ],
            );
            let n = raw(
                nr::READ,
                [fd as usize, head.as_mut_ptr() as usize, 4, 0, 0, 0],
            );
            raw(nr::CLOSE, [fd as usize, 0, 0, 0, 0, 0]);
            let mode = u32::from(u16::from_ne_bytes([stx[28], stx[29]]));
            if r < 0 || mode & S_IFMT != S_IFREG || mode & 0o111 == 0 {
                return -EACCES;
            }
            if !(n == 4 && head == *b"\x7fELF" || n >= 2 && head[..2] == *b"#!") {
                return -ENOEXEC;
            }
            if dirfd as i32 as isize != AT_FDCWD && *(path as *const u8) != b'/' {
                // Relative to a descriptor the new process will not have a name for.
                canon = raw(nr::MMAP, [0, PATH_MAX, 3, 0x22, usize::MAX, 0]);
                if canon < 0 {
                    return -ENOMEM;
                }
                core::slice::from_raw_parts_mut(canon as *mut u8, sc.glen)
                    .copy_from_slice(&sc.g[..sc.glen]);
                program = canon as usize;
            }
        } // the slot is free again: a vfork child must not keep it when the exec succeeds

        let mut argc = 0;
        while argv != 0 && *(argv as *const usize).add(argc) != 0 {
            argc += 1;
        }
        // The launcher, `--opts` and its one argument, `--argv0` and its, `--`, the program, the
        // guest's own arguments after its first, and the end.
        let need = argc + 8;
        let mut small = [0usize; EXEC_ARGS];
        let mut mapped = 0;
        let out: *mut usize = if need <= small.len() {
            small.as_mut_ptr()
        } else {
            mapped = raw(nr::MMAP, [0, need * 8, 3, 0x22, usize::MAX, 0]);
            if mapped < 0 {
                if canon > 0 {
                    raw(nr::MUNMAP, [canon as usize, PATH_MAX, 0, 0, 0, 0]);
                }
                return -ENOMEM;
            }
            mapped as *mut usize
        };
        let opts = if st.opts.is_null() {
            c"".as_ptr() as usize
        } else {
            st.opts as usize
        };
        let head = [
            st.self_path as usize,
            c"--opts".as_ptr() as usize,
            opts,
            c"--argv0".as_ptr() as usize,
            if argc > 0 {
                *(argv as *const usize)
            } else {
                program
            },
            c"--".as_ptr() as usize,
            program,
        ];
        let mut n = 0;
        for p in head {
            *out.add(n) = p;
            n += 1;
        }
        for i in 1..argc {
            *out.add(n) = *(argv as *const usize).add(i);
            n += 1;
        }
        *out.add(n) = 0;
        let r = raw(
            nr::EXECVE,
            [st.self_path as usize, out as usize, envp, 0, 0, 0],
        );
        // Still here: it failed. (After a success in a `vfork` child, which shares the parent's
        // memory, these two mappings stay behind in the parent; see the design note's limits.)
        if mapped > 0 {
            raw(nr::MUNMAP, [mapped as usize, need * 8, 0, 0, 0, 0]);
        }
        if canon > 0 {
            raw(nr::MUNMAP, [canon as usize, PATH_MAX, 0, 0, 0, 0]);
        }
        r
    }
}

/// How many `execve` arguments fit without a mapping: the seven the launcher adds and 24 of the
/// guest's.
const EXEC_ARGS: usize = 32;

const SIGSYS_BIT: u64 = 1 << (SIGSYS - 1);

/// The guest's signal dispositions. SIGSYS stays the launcher's in the kernel, and the guest's own
/// action for it is kept here (see `handler.rs`). No action may block SIGSYS while it runs: a trapped
/// call made with SIGSYS blocked kills the process.
unsafe fn sigaction(a: [usize; 6]) -> isize {
    let (sig, act, old) = (a[0], a[1] as *const [usize; 4], a[2] as *mut [usize; 4]);
    // SAFETY: the kernel's sigaction layout on both architectures: handler, flags, restorer, mask.
    unsafe {
        if sig == SIGSYS {
            if a[3] != 8 {
                return -EINVAL;
            }
            let st = state();
            let previous = st.guest_sigsys;
            if !act.is_null() {
                st.guest_sigsys = act.read_unaligned();
            }
            if !old.is_null() {
                old.write_unaligned(previous);
            }
            return 0;
        }
        if act.is_null() {
            return raw(nr::RT_SIGACTION, a);
        }
        let mut copy = act.read_unaligned();
        copy[3] &= !(SIGSYS_BIT as usize);
        raw(
            nr::RT_SIGACTION,
            [sig, copy.as_ptr() as usize, a[2], a[3], 0, 0],
        )
    }
}

/// A thread may not block SIGSYS either. libc blocks every signal around `fork` and thread creation,
/// and programs block it with their other signals.
unsafe fn sigprocmask(a: [usize; 6]) -> isize {
    const SIG_UNBLOCK: usize = 1;
    // SAFETY: `a[1]` points at a signal set of `a[3]` bytes when not null.
    unsafe {
        if a[1] == 0 || a[0] == SIG_UNBLOCK || a[3] != 8 {
            return raw(nr::RT_SIGPROCMASK, a);
        }
        let set = (a[1] as *const u64).read_unaligned() & !SIGSYS_BIT;
        raw(
            nr::RT_SIGPROCMASK,
            [a[0], &set as *const u64 as usize, a[2], a[3], 0, 0],
        )
    }
}

/// The guest's uid and gid. `i` is 0 for uid, 1 for gid.
fn id(i: usize) -> isize {
    let st = state();
    st.fake.map_or(st.real[i], |f| f[i]) as isize
}

unsafe fn getres(a: [usize; 6], i: usize) -> isize {
    for p in &a[..3] {
        if *p == 0 {
            return -EFAULT;
        }
        // SAFETY: three uid_t pointers from the guest.
        unsafe { (*p as *mut u32).write_unaligned(id(i) as u32) };
    }
    0
}

/// A call only root may make. A guest that believes it is root makes them (`chown` in a package
/// script, `setgroups` before dropping privileges); as under proot's `-0`, they report success.
unsafe fn privileged(r: isize) -> isize {
    if state().fake.is_some() && (r == -EPERM || r == -EACCES || r == -ENOSYS || r == -EINVAL) {
        0
    } else {
        r
    }
}

/// The old x86-64 calls with a newer equivalent. Android's app filter traps them (bionic never makes
/// them) and x86-64 glibc still does. Returns the call to make instead.
#[cfg(target_arch = "x86_64")]
unsafe fn modern(n: usize, a: [usize; 6]) -> Result<(usize, [usize; 6]), isize> {
    let cwd = AT_FDCWD as usize;
    const SIGCHLD: usize = 17;
    Ok(match n {
        nr::OPEN => (nr::OPENAT, [cwd, a[0], a[1], a[2], 0, 0]),
        nr::CREAT => (nr::OPENAT, [cwd, a[0], 0o1101, a[1], 0, 0]), // O_CREAT|O_WRONLY|O_TRUNC
        nr::STAT => (nr::NEWFSTATAT, [cwd, a[0], a[1], 0, 0, 0]),
        nr::LSTAT => (nr::NEWFSTATAT, [cwd, a[0], a[1], AT_SYMLINK_NOFOLLOW, 0, 0]),
        nr::ACCESS => (nr::FACCESSAT, [cwd, a[0], a[1], 0, 0, 0]),
        nr::RENAME => (nr::RENAMEAT, [cwd, a[0], cwd, a[1], 0, 0]),
        nr::MKDIR => (nr::MKDIRAT, [cwd, a[0], a[1], 0, 0, 0]),
        nr::RMDIR => (nr::UNLINKAT, [cwd, a[0], AT_REMOVEDIR, 0, 0, 0]),
        nr::LINK => (nr::LINKAT, [cwd, a[0], cwd, a[1], 0, 0]),
        nr::UNLINK => (nr::UNLINKAT, [cwd, a[0], 0, 0, 0, 0]),
        nr::SYMLINK => (nr::SYMLINKAT, [a[0], cwd, a[1], 0, 0, 0]),
        nr::READLINK => (nr::READLINKAT, [cwd, a[0], a[1], a[2], 0, 0]),
        nr::CHMOD => (nr::FCHMODAT, [cwd, a[0], a[1], 0, 0, 0]),
        nr::CHOWN => (nr::FCHOWNAT, [cwd, a[0], a[1], a[2], 0, 0]),
        nr::LCHOWN => (
            nr::FCHOWNAT,
            [cwd, a[0], a[1], a[2], AT_SYMLINK_NOFOLLOW, 0],
        ),
        nr::MKNOD => (nr::MKNODAT, [cwd, a[0], a[1], a[2], 0, 0]),
        nr::UTIME | nr::UTIMES | nr::FUTIMESAT => {
            // Seconds, or seconds and microseconds, to the timespec pair utimensat takes.
            let (dirfd, path, times) = if n == nr::FUTIMESAT {
                (a[0], a[1], a[2])
            } else {
                (cwd, a[0], a[1])
            };
            if times == 0 {
                return Err(
                    unsafe { dispatch(nr::UTIMENSAT, [dirfd, path, 0, 0, 0, 0]) }
                        .unwrap_or(-ENOSYS),
                );
            }
            // SAFETY: two `long`s (utime) or two timevals (utimes) from the guest.
            let t = unsafe { core::slice::from_raw_parts(times as *const i64, 4) };
            let ts = if n == nr::UTIME {
                [t[0], 0, t[1], 0]
            } else {
                [t[0], t[1] * 1000, t[2], t[3] * 1000]
            };
            return Err(unsafe {
                dispatch(nr::UTIMENSAT, [dirfd, path, ts.as_ptr() as usize, 0, 0, 0])
            }
            .unwrap_or(-ENOSYS));
        }
        nr::POLL | nr::PAUSE => {
            let (fds, count, ms) = if n == nr::PAUSE {
                (0, 0, -1)
            } else {
                (a[0], a[1], a[2] as i32)
            };
            let ts = [i64::from(ms / 1000), i64::from(ms % 1000) * 1_000_000];
            let ts = if ms < 0 { 0 } else { ts.as_ptr() as usize };
            // SAFETY: ppoll with the guest's descriptors; `ts` outlives the call.
            return Err(unsafe { raw(nr::PPOLL, [fds, count, ts, 0, 8, 0]) });
        }
        nr::SELECT => {
            let ts = if a[4] == 0 {
                [0; 2]
            } else {
                // SAFETY: a timeval from the guest.
                let tv = unsafe { core::slice::from_raw_parts(a[4] as *const i64, 2) };
                [tv[0], tv[1] * 1000]
            };
            let ts = if a[4] == 0 { 0 } else { ts.as_ptr() as usize };
            // SAFETY: pselect6 with the guest's sets; `ts` outlives the call.
            return Err(unsafe { raw(nr::PSELECT6, [a[0], a[1], a[2], a[3], ts, 0]) });
        }
        nr::DUP2 if a[0] == a[1] => {
            // SAFETY: fcntl(F_GETFD) only reports whether the descriptor is open.
            let r = unsafe { raw(72, [a[0], 1, 0, 0, 0, 0]) };
            return Err(if r < 0 { r } else { a[0] as isize });
        }
        nr::DUP2 => (nr::DUP3, [a[0], a[1], 0, 0, 0, 0]),
        nr::PIPE => (nr::PIPE2, [a[0], 0, 0, 0, 0, 0]),
        // vfork as fork: a child that shares this signal frame would corrupt it for the parent.
        nr::FORK | nr::VFORK => (nr::CLONE, [SIGCHLD, 0, 0, 0, 0, 0]),
        nr::GETPGRP => (nr::GETPGID, [0; 6]),
        nr::ALARM => {
            // setitimer rounds nothing; alarm reports the seconds that were left, rounded up.
            let new = [0i64, 0, a[0] as i64, 0];
            let mut old = [0i64; 4];
            // SAFETY: two itimervals of the launcher's own.
            let r = unsafe {
                raw(
                    nr::SETITIMER,
                    [0, new.as_ptr() as usize, old.as_mut_ptr() as usize, 0, 0, 0],
                )
            };
            return Err(if r < 0 {
                r
            } else {
                (old[2] + i64::from(old[3] > 0)) as isize
            });
        }
        nr::TIME => {
            let mut ts = [0i64; 2];
            // SAFETY: a timespec of the launcher's own; then the guest's `time_t` when it gave one.
            unsafe {
                raw(nr::CLOCK_GETTIME, [0, ts.as_mut_ptr() as usize, 0, 0, 0, 0]);
                if a[0] != 0 {
                    (a[0] as *mut i64).write_unaligned(ts[0]);
                }
            }
            return Err(ts[0] as isize);
        }
        nr::GETDENTS => {
            // The old record keeps the file type in its last byte, the new one before the name.
            // SAFETY: the guest's buffer, filled by the kernel with whole records.
            unsafe {
                let r = raw(nr::GETDENTS64, a);
                let mut at = 0;
                while r > 0 && at < r as usize {
                    let rec = (a[1] + at) as *mut u8;
                    let len = usize::from((rec.add(16) as *const u16).read_unaligned());
                    let kind = *rec.add(18);
                    core::ptr::copy(rec.add(19), rec.add(18), len - 19);
                    *rec.add(len - 1) = kind;
                    at += len;
                }
                return Err(r);
            }
        }
        nr::EPOLL_CREATE => (nr::EPOLL_CREATE1, [0; 6]),
        nr::EPOLL_WAIT => (nr::EPOLL_PWAIT, [a[0], a[1], a[2], a[3], 0, 8]),
        nr::INOTIFY_INIT => (nr::INOTIFY_INIT1, [0; 6]),
        nr::SIGNALFD => (nr::SIGNALFD4, [a[0], a[1], a[2], 0, 0, 0]),
        nr::EVENTFD => (nr::EVENTFD2, [a[0], 0, 0, 0, 0, 0]),
        _ => (n, a),
    })
}

#[cfg(target_arch = "aarch64")]
unsafe fn modern(n: usize, a: [usize; 6]) -> Result<(usize, [usize; 6]), isize> {
    Ok((n, a))
}

/// Answers system call `n`, or returns `None` for one the launcher has no part in.
///
/// # Safety
/// `a` must be the arguments a guest gave the kernel for `n`.
pub unsafe fn dispatch(n: usize, a: [usize; 6]) -> Option<isize> {
    // SAFETY: throughout, each arm passes the guest's own arguments on, with paths replaced by their
    // host paths in buffers that outlive the call.
    unsafe {
        let asked = n;
        let st = state();
        let (n, a) = match modern(n, a) {
            Ok(v) => v,
            Err(r) => return Some(r),
        };
        Some(match n {
            nr::OPENAT => {
                // A file with no name yet, to be named by a link once written (ostree, Flatpak). No
                // app can make that link on Android, and a chain needs a name to move aside. So
                // the answer is that of a filesystem without the feature, which every caller has
                // to expect: they write under a temporary name. With O_EXCL it never gets one.
                if a[2] & (O_TMPFILE_BIT | O_EXCL) == O_TMPFILE_BIT && !st.cfg.l2s_prefix.is_empty()
                {
                    return Some(-EOPNOTSUPP);
                }
                let last =
                    if a[2] & O_NOFOLLOW != 0 || a[2] & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL {
                        Last::NoFollow
                    } else {
                        Last::Follow
                    };
                with_at(n, a, 0, last)
            }
            nr::OPENAT2 => {
                // struct open_how { flags, mode, resolve }. The RESOLVE_* limits are not applied.
                if a[2] == 0 || a[3] < 16 {
                    return Some(-EINVAL);
                }
                let how = core::slice::from_raw_parts(a[2] as *const u64, 2);
                return dispatch(
                    nr::OPENAT,
                    [a[0], a[1], how[0] as usize, how[1] as usize, 0, 0],
                );
            }
            nr::NEWFSTATAT => stat_at(n, a, a[2], STAT),
            nr::STATX => stat_at(n, a, a[4], STATX),
            nr::FSTAT => {
                let r = raw(n, a);
                if r == 0 {
                    fix_stat(a[1], STAT, None);
                }
                r
            }
            nr::FACCESSAT => with_at(n, [a[0], a[1], a[2], 0, 0, 0], 0, Last::Follow),
            nr::FACCESSAT2 => {
                let r = with_at(n, a, 0, follow_unless(a[3], AT_SYMLINK_NOFOLLOW));
                // Android's filter refuses the new call up to Android 16; the old one has no flags.
                if r == -ENOSYS && a[3] & !AT_SYMLINK_NOFOLLOW == 0 {
                    with_at(
                        nr::FACCESSAT,
                        [a[0], a[1], a[2], 0, 0, 0],
                        0,
                        follow_unless(a[3], AT_SYMLINK_NOFOLLOW),
                    )
                } else {
                    r
                }
            }
            nr::READLINKAT => readlink_at(a),
            nr::GETCWD => getcwd(a[0], a[1]),
            nr::CHDIR
            | nr::STATFS
            | nr::TRUNCATE
            | nr::SETXATTR
            | nr::GETXATTR
            | nr::LISTXATTR
            | nr::REMOVEXATTR => with_path(n, a, Last::Follow),
            nr::LSETXATTR | nr::LGETXATTR | nr::LLISTXATTR | nr::LREMOVEXATTR => {
                with_path(n, a, Last::NoFollow)
            }
            nr::CHROOT => match at(AT_FDCWD as usize, a[0], Last::Follow) {
                Ok((sc, _)) if sc.glen == 0 => 0, // to the root it already has
                Ok(_) => -EPERM,
                Err(e) => e,
            },
            nr::MKDIRAT | nr::MKNODAT => with_at(n, a, 0, Last::Entry),
            // A name of a link2symlink chain takes one off the chain's count when it goes.
            nr::UNLINKAT if a[2] & AT_REMOVEDIR == 0 && !st.cfg.l2s_prefix.is_empty() => {
                match at(a[0], a[1], Last::Entry) {
                    Err(e) => e,
                    Ok((mut sc, res)) => {
                        let chain = (res.dirfd == AT_FDCWD)
                            .then(|| crate::l2s::chain_of(&st.cfg, &mut sc))
                            .flatten();
                        let name = [res.dirfd as usize, sc.host.as_ptr() as usize, a[2], 0, 0, 0];
                        let r = on_path(n, name, &mut sc.host, &res);
                        if let (0, Some(len)) = (r, chain) {
                            crate::l2s::drop_one(&mut sc, len);
                        }
                        r
                    }
                }
            }
            nr::UNLINKAT => with_at(n, a, 0, Last::Entry),
            nr::SYMLINKAT => with_at(n, a, 1, Last::Entry), // the target is text; it stays a guest path
            nr::RENAMEAT | nr::RENAMEAT2 | nr::LINKAT => {
                let first = if n == nr::LINKAT {
                    follow_unless(!a[4], AT_SYMLINK_FOLLOW)
                } else {
                    Last::Entry
                };
                let (mut from, r1) = match at(a[0], a[1], first) {
                    Ok(v) => v,
                    Err(e) => return Some(e),
                };
                let (mut to, r2) = match at(a[2], a[3], Last::Entry) {
                    Ok(v) => v,
                    Err(e) => return Some(e),
                };
                let ours = r1.dirfd == AT_FDCWD && r2.dirfd == AT_FDCWD;
                if n == nr::LINKAT && ours && !st.cfg.l2s_prefix.is_empty() {
                    // Under --link2symlink every hard link is a chain, as under proot: the kernel
                    // refuses the real thing on Android, and a tree is one or the other.
                    let mut data = r1.l2s;
                    if first == Last::Follow && crate::path::is_magic(&from.g[..from.glen]) {
                        // /proc/self/fd/N: the file the descriptor is of, not the link in /proc.
                        data = match crate::l2s::behind(&st.cfg, &mut from) {
                            Ok(data) => data,
                            Err(e) => return Some(e),
                        };
                    }
                    return Some(crate::l2s::link(&st.cfg, &mut from, data, &mut to));
                }
                // A name of a chain that this replaces takes one off the chain's count.
                let replaced = (n != nr::LINKAT && ours && (n == nr::RENAMEAT || a[4] == 0))
                    .then(|| crate::l2s::chain_of(&st.cfg, &mut to))
                    .flatten();
                let names = [
                    r1.dirfd as usize,
                    from.host.as_ptr() as usize,
                    r2.dirfd as usize,
                    to.host.as_ptr() as usize,
                    a[4],
                    0,
                ];
                let mut r = raw(n, names);
                if r == -EACCES && ours && lift::plays_root() {
                    // Moving a directory to another one writes to it, too: its `..` changes.
                    let _dirs = (lift::parent(&mut from.host), lift::parent(&mut to.host));
                    let _moved = lift::itself(&from.host);
                    r = raw(n, names);
                }
                let r = if n == nr::LINKAT && r == -EACCES {
                    -EPERM // Android's policy denies link(2) to apps; EPERM is what callers fall back on
                } else if n == nr::RENAMEAT2 && r == -ENOSYS && a[4] == 0 {
                    raw(
                        nr::RENAMEAT,
                        [
                            r1.dirfd as usize,
                            from.host.as_ptr() as usize,
                            r2.dirfd as usize,
                            to.host.as_ptr() as usize,
                            0,
                            0,
                        ],
                    )
                } else {
                    r
                };
                if let (0, Some(len)) = (r, replaced) {
                    crate::l2s::drop_one(&mut to, len);
                }
                r
            }
            nr::FCHMODAT => with_at(n, [a[0], a[1], a[2], 0, 0, 0], 0, Last::Follow),
            nr::FCHMODAT2 => {
                let r = with_at(n, a, 0, follow_unless(a[3], AT_SYMLINK_NOFOLLOW));
                if r == -ENOSYS && a[3] == 0 {
                    with_at(nr::FCHMODAT, [a[0], a[1], a[2], 0, 0, 0], 0, Last::Follow)
                } else {
                    r
                }
            }
            nr::FCHOWNAT => privileged(if a[1] != 0 && *(a[1] as *const u8) == 0 {
                raw(n, a) // AT_EMPTY_PATH
            } else {
                with_at(n, a, 0, follow_unless(a[4], AT_SYMLINK_NOFOLLOW))
            }),
            nr::FCHOWN => privileged(raw(n, a)),
            nr::UTIMENSAT if a[1] == 0 => raw(n, a), // futimens
            nr::UTIMENSAT => with_at(n, a, 0, follow_unless(a[3], AT_SYMLINK_NOFOLLOW)),
            nr::INOTIFY_ADD_WATCH => {
                const IN_DONT_FOLLOW: usize = 0x0200_0000;
                match at(AT_FDCWD as usize, a[1], follow_unless(a[2], IN_DONT_FOLLOW)) {
                    Ok((sc, _)) => raw(n, [a[0], sc.host.as_ptr() as usize, a[2], 0, 0, 0]),
                    Err(e) => e,
                }
            }
            nr::EXECVE => exec(AT_FDCWD as usize, a[0], a[1], a[2]),
            nr::EXECVEAT if a[4] & AT_EMPTY_PATH != 0 => -ENOSYS, // fexecve: libc falls back to /proc/self/fd
            nr::EXECVEAT => exec(a[0], a[1], a[2], a[3]),
            nr::BIND => socket_path(n, a, 1, Last::Entry),
            nr::CONNECT => socket_path(n, a, 1, Last::Follow),
            nr::SENDTO => socket_path(n, a, 4, Last::Follow),
            nr::ACCEPT => raw(nr::ACCEPT4, [a[0], a[1], a[2], 0, 0, 0]), // Android allows only accept4
            nr::RT_SIGACTION => sigaction(a),
            nr::RT_SIGPROCMASK => sigprocmask(a),
            nr::GETUID | nr::GETEUID => id(0),
            nr::GETGID | nr::GETEGID => id(1),
            nr::GETRESUID => getres(a, 0),
            nr::GETRESGID => getres(a, 1),
            nr::GETGROUPS if state().fake.is_some() => {
                if a[0] >= 1 && a[1] != 0 {
                    (a[1] as *mut u32).write_unaligned(id(1) as u32);
                }
                1
            }
            nr::GETGROUPS => raw(n, a),
            nr::SETUID
            | nr::SETGID
            | nr::SETREUID
            | nr::SETREGID
            | nr::SETRESUID
            | nr::SETRESGID
            | nr::SETGROUPS => privileged(-EPERM),
            nr::SETFSUID => id(0),
            nr::SETFSGID => id(1),
            // glibc carries on without these; the kernel's own answer on Android is a trap.
            nr::RSEQ | nr::SET_ROBUST_LIST | nr::CLONE3 | nr::EPOLL_PWAIT2 => -ENOSYS,
            // New calls that take a path and that Android refuses. Callers fall back to the old ones
            // (Flatpak from open_tree to openat, libc from the xattr calls).
            nr::OPEN_TREE
            | nr::MOVE_MOUNT
            | nr::FSPICK
            | nr::MOUNT_SETATTR
            | nr::OPEN_TREE_ATTR
            | nr::SETXATTRAT
            | nr::GETXATTRAT
            | nr::LISTXATTRAT
            | nr::REMOVEXATTRAT => -ENOSYS,
            // An old call whose replacement needs nothing more from the launcher (`pipe`, `dup2`).
            _ if n != asked => raw(n, a),
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_count_is_read_from_the_data_file_name() {
        assert_eq!(crate::l2s::count(b"/d/.l2s.name0001.0003"), Some(3));
        assert_eq!(crate::l2s::count(b"/d/.l2s.name0001.12345"), Some(12345));
        assert_eq!(crate::l2s::count(b"/d/.l2s.name0001."), None);
        assert_eq!(crate::l2s::count(b"/d/.l2s.name0001.x2"), None);
    }

    #[test]
    fn calls_the_launcher_has_no_part_in_are_left_alone() {
        // SAFETY: getpid and an unassigned number; neither is answered here.
        unsafe {
            assert_eq!(dispatch(nr::GETPID, [0; 6]), None);
            assert_eq!(dispatch(9999, [0; 6]), None);
            assert_eq!(dispatch(nr::RSEQ, [0; 6]), Some(-ENOSYS));
        }
    }
}
