//! The exported C symbols: `open` and its relatives, `ioctl`, and `stat` and its relatives.
//!
//! As in usbshim, variadic libc functions are declared with their fixed arguments, which on
//! x86_64 and aarch64 Linux are passed the same way; and nothing on the path every `open`, `stat`
//! and `ioctl` in the process takes may allocate (a program's own `malloc` may be starting up).

use crate::desc::{self, Desc};
use libc::{c_char, c_int, c_ulong, c_void, mode_t};
use std::ffi::CStr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

macro_rules! real {
    ($name:literal, $ty:ty) => {{
        static CELL: AtomicUsize = AtomicUsize::new(0);
        let mut p = CELL.load(Ordering::Relaxed);
        if p == 0 {
            // SAFETY: a NUL-terminated name; RTLD_NEXT is always a valid handle.
            p = unsafe { libc::dlsym(libc::RTLD_NEXT, concat!($name, "\0").as_ptr().cast()) }
                as usize;
            CELL.store(p, Ordering::Relaxed);
        }
        // SAFETY: the symbol is the libc function of that name, whose type `$ty` is.
        (p != 0).then(|| unsafe { std::mem::transmute::<usize, $ty>(p) })
    }};
}

fn set_errno(e: c_int) {
    // SAFETY: __errno_location is the calling thread's errno.
    unsafe { *libc::__errno_location() = e };
}

fn env(name: &CStr) -> Option<&'static [u8]> {
    // SAFETY: a NUL-terminated name; the value lives as long as the environment does.
    let v = unsafe { libc::getenv(name.as_ptr()) };
    if v.is_null() {
        return None;
    }
    // SAFETY: getenv returns a NUL-terminated string.
    Some(unsafe { CStr::from_ptr(v) }.to_bytes()).filter(|v| !v.is_empty())
}

/// `eventN`'s N when `path` is absolute and in the input directory.
fn node(path: *const c_char) -> Option<u32> {
    if path.is_null() {
        return None;
    }
    // SAFETY: the caller's NUL-terminated path.
    let p = unsafe { CStr::from_ptr(path) }.to_bytes();
    match env(c"PADSHIM_DIR") {
        Some(dir) => desc::node(dir, p),
        None => desc::node(b"/dev/input/", p),
    }
}

/// An open controller: the socket, which socket it is (so a number used again for something
/// else isn't taken for it), and the effect ids in use.
#[derive(Clone, Copy)]
struct Slot {
    fd: c_int,
    ino: libc::ino_t,
    desc: Desc,
    effects: u16,
}

static SLOTS: Mutex<[Option<Slot>; 16]> = Mutex::new([None; 16]);

fn fstat(fd: c_int) -> Option<libc::stat> {
    // SAFETY: an all-zero stat is a valid out-buffer.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstat only writes the buffer.
    (unsafe { libc::fstat(fd, &mut st) } == 0).then_some(st)
}

fn peer_uid(fd: c_int) -> Option<libc::uid_t> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the buffer and its length are a ucred's.
    let r = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    (r == 0).then_some(cred.uid)
}

/// Our real uid, read as the peer's is: `getuid()` may be faked (proot's `-0`).
fn own_uid() -> Option<libc::uid_t> {
    let mut pair = [0 as c_int; 2];
    // SAFETY: socketpair writes the two fds.
    if unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
            0,
            pair.as_mut_ptr(),
        )
    } != 0
    {
        return None;
    }
    let uid = peer_uid(pair[0]);
    // SAFETY: fds made above.
    unsafe {
        libc::close(pair[0]);
        libc::close(pair[1]);
    }
    uid
}

fn send(fd: c_int, record: &[u8; desc::EVENT]) -> bool {
    // SAFETY: a buffer of that length.
    let n = unsafe { libc::send(fd, record.as_ptr().cast(), record.len(), libc::MSG_NOSIGNAL) };
    n == record.len() as isize
}

/// A socket to the host for the controller `d`, or the errno.
fn connect(d: &Desc, flags: c_int) -> Result<c_int, c_int> {
    let name = env(c"DROIDC_PAD_SOCKET").ok_or(libc::ENODEV)?;
    // SAFETY: all-zero is a valid sockaddr_un.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    if name.len() + 1 > addr.sun_path.len() {
        return Err(libc::ENODEV);
    }
    // Abstract: a NUL, then the name.
    for (to, from) in addr.sun_path[1..].iter_mut().zip(name) {
        *to = *from as c_char;
    }
    let len = (std::mem::size_of::<libc::sa_family_t>() + 1 + name.len()) as libc::socklen_t;
    // SAFETY: plain socket calls on an fd made here.
    unsafe {
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(libc::ENODEV);
        }
        let ok = libc::connect(fd, (&raw const addr).cast(), len) == 0
            && peer_uid(fd).is_some_and(|peer| Some(peer) == own_uid())
            && send(fd, &desc::hello(d));
        if !ok {
            libc::close(fd);
            return Err(libc::ENODEV);
        }
        if flags & libc::O_CLOEXEC == 0 {
            libc::fcntl(fd, libc::F_SETFD, 0);
        }
        if flags & libc::O_NONBLOCK != 0 {
            libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK);
        }
        Ok(fd)
    }
}

/// What every open returns: the real result `r`, unless it opened a placeholder, whose place the
/// socket to the host takes.
fn swap(path: *const c_char, flags: c_int, r: c_int) -> c_int {
    if r < 0 || node(path).is_none() {
        return r;
    }
    if !fstat(r).is_some_and(|st| st.st_mode & libc::S_IFMT == libc::S_IFREG) {
        return r; // a real input device
    }
    let mut buf = [0u8; desc::MAX];
    // SAFETY: reads into a buffer of that length from the fd the real open returned.
    let n = unsafe { libc::pread(r, buf.as_mut_ptr().cast(), buf.len(), 0) };
    let Some(d) = usize::try_from(n).ok().and_then(|n| desc::parse(&buf[..n])) else {
        return r; // some other file
    };
    // SAFETY: the placeholder's fd, which nothing else has seen yet.
    unsafe { libc::close(r) };
    match connect(&d, flags) {
        Ok(fd) => {
            let slot = fstat(fd).map(|st| Slot {
                fd,
                ino: st.st_ino,
                desc: d,
                effects: 0,
            });
            if let Ok(mut slots) = SLOTS.lock() {
                // Its number, or one whose socket is gone, or a free one.
                let at = slots
                    .iter()
                    .position(|s| s.is_some_and(|s| s.fd == fd))
                    .or_else(|| slots.iter().position(Option::is_none))
                    .or_else(|| {
                        slots.iter().position(|s| {
                            s.is_some_and(|s| !fstat(s.fd).is_some_and(|st| st.st_ino == s.ino))
                        })
                    });
                if let Some(at) = at {
                    slots[at] = slot;
                }
            }
            fd
        }
        Err(e) => {
            set_errno(e);
            -1
        }
    }
}

type OpenFn = unsafe extern "C" fn(*const c_char, c_int, mode_t) -> c_int;
type OpenAtFn = unsafe extern "C" fn(c_int, *const c_char, c_int, mode_t) -> c_int;
type Open2Fn = unsafe extern "C" fn(*const c_char, c_int) -> c_int;
type OpenAt2Fn = unsafe extern "C" fn(c_int, *const c_char, c_int) -> c_int;

macro_rules! export_open {
    ($sym:ident, $name:literal) => {
        /// # Safety
        /// Called as libc's `open`; `path` is a NUL-terminated string.
        #[allow(unknown_lints, invalid_runtime_symbol_definitions)]
        #[no_mangle]
        pub unsafe extern "C" fn $sym(path: *const c_char, flags: c_int, mode: mode_t) -> c_int {
            let Some(real) = real!($name, OpenFn) else {
                set_errno(libc::ENOSYS);
                return -1;
            };
            // SAFETY: the real function, with the caller's arguments.
            swap(path, flags, unsafe { real(path, flags, mode) })
        }
    };
}

macro_rules! export_openat {
    ($sym:ident, $name:literal) => {
        /// # Safety
        /// Called as libc's `openat`; `path` is a NUL-terminated string.
        #[allow(unknown_lints, invalid_runtime_symbol_definitions)]
        #[no_mangle]
        pub unsafe extern "C" fn $sym(
            dirfd: c_int,
            path: *const c_char,
            flags: c_int,
            mode: mode_t,
        ) -> c_int {
            let Some(real) = real!($name, OpenAtFn) else {
                set_errno(libc::ENOSYS);
                return -1;
            };
            // SAFETY: the real function, with the caller's arguments.
            swap(path, flags, unsafe { real(dirfd, path, flags, mode) })
        }
    };
}

macro_rules! export_open_2 {
    ($sym:ident, $name:literal) => {
        /// # Safety
        /// Called as glibc's `__open_2`; `path` is a NUL-terminated string.
        #[no_mangle]
        pub unsafe extern "C" fn $sym(path: *const c_char, flags: c_int) -> c_int {
            let Some(real) = real!($name, Open2Fn) else {
                set_errno(libc::ENOSYS);
                return -1;
            };
            // SAFETY: the real function, with the caller's arguments.
            swap(path, flags, unsafe { real(path, flags) })
        }
    };
}

macro_rules! export_openat_2 {
    ($sym:ident, $name:literal) => {
        /// # Safety
        /// Called as glibc's `__openat_2`; `path` is a NUL-terminated string.
        #[no_mangle]
        pub unsafe extern "C" fn $sym(dirfd: c_int, path: *const c_char, flags: c_int) -> c_int {
            let Some(real) = real!($name, OpenAt2Fn) else {
                set_errno(libc::ENOSYS);
                return -1;
            };
            // SAFETY: the real function, with the caller's arguments.
            swap(path, flags, unsafe { real(dirfd, path, flags) })
        }
    };
}

export_open!(open, "open");
export_open!(open64, "open64");
export_openat!(openat, "openat");
export_openat!(openat64, "openat64");
export_open_2!(__open_2, "__open_2");
export_open_2!(__open64_2, "__open64_2");
export_openat_2!(__openat_2, "__openat_2");
export_openat_2!(__openat64_2, "__openat64_2");

type IoctlFn = unsafe extern "C" fn(c_int, c_ulong, *mut c_void) -> c_int;

/// The controller behind `fd`, if it is one of ours and still the socket it was.
fn slot(fd: c_int) -> Option<usize> {
    let slots = SLOTS.lock().ok()?;
    let at = slots.iter().position(|s| s.is_some_and(|s| s.fd == fd))?;
    let ino = slots[at]?.ino;
    drop(slots);
    fstat(fd).is_some_and(|st| st.st_ino == ino).then_some(at)
}

/// An evdev ioctl on one of our sockets.
fn evdev(at: usize, fd: c_int, request: c_ulong, arg: *mut c_void) -> c_int {
    let nr = (request & 0xff) as u8;
    let size = ((request >> 16) & 0x3fff) as usize;
    let Ok(mut slots) = SLOTS.lock() else {
        set_errno(libc::EIO);
        return -1;
    };
    let Some(s) = slots[at].as_mut() else {
        set_errno(libc::EBADF);
        return -1;
    };
    let result = match nr {
        // EVIOCSFF: remember the effect's id, tell the host its strength.
        0x80 if !arg.is_null() => {
            // SAFETY: EVIOCSFF's argument is the caller's ff_effect.
            let e = unsafe { &mut *arg.cast::<libc::ff_effect>() };
            if e.type_ != desc::FF_RUMBLE {
                Err(libc::EINVAL)
            } else {
                let id = if (0..desc::EFFECTS).contains(&i32::from(e.id)) {
                    Some(e.id as u16)
                } else {
                    (0..desc::EFFECTS as u16).find(|i| s.effects & (1 << i) == 0)
                };
                match id {
                    None => Err(libc::ENOSPC),
                    Some(id) => {
                        s.effects |= 1 << id;
                        e.id = id as i16;
                        // The union's first member for a rumble: strong, then weak.
                        let (strong, weak) = (e.u[0] as u16, (e.u[0] >> 16) as u16);
                        let value = desc::upload(strong, weak, e.replay.length);
                        if send(fd, &desc::record(desc::UPLOAD, id, value)) {
                            Ok(0)
                        } else {
                            Err(libc::ENODEV)
                        }
                    }
                }
            }
        }
        // EVIOCRMFF: the id is the argument itself.
        0x81 => {
            let id = arg as usize;
            if id < desc::EFFECTS as usize {
                s.effects &= !(1 << id);
                send(fd, &desc::record(desc::ERASE, id as u16, 0));
                Ok(0)
            } else {
                Err(libc::EINVAL)
            }
        }
        // EVIOCGRAB, EVIOCREVOKE, EVIOCSCLOCKID: nothing to do.
        0x90 | 0x91 | 0xa0 => Ok(0),
        _ if arg.is_null() || size == 0 => Err(libc::EINVAL),
        _ => {
            // SAFETY: a reading ioctl's argument is a buffer of the size its number says.
            let out = unsafe { std::slice::from_raw_parts_mut(arg.cast::<u8>(), size) };
            desc::answer(&s.desc, nr, out)
        }
    };
    match result {
        Ok(r) => r,
        Err(e) => {
            set_errno(e);
            -1
        }
    }
}

/// # Safety
/// Called as libc's `ioctl`.
#[allow(unknown_lints, invalid_runtime_symbol_definitions)]
#[no_mangle]
pub unsafe extern "C" fn ioctl(fd: c_int, request: c_ulong, arg: *mut c_void) -> c_int {
    // evdev's are type 'E'; everything else is someone else's, and by far the most.
    if (request >> 8) & 0xff == 0x45 {
        if let Some(at) = slot(fd) {
            return evdev(at, fd, request, arg);
        }
    }
    let Some(real) = real!("ioctl", IoctlFn) else {
        set_errno(libc::ENOSYS);
        return -1;
    };
    // SAFETY: the real function, with the caller's arguments.
    unsafe { real(fd, request, arg) }
}

/// The kernel's `stat`, then a placeholder made to look like the character device it stands for:
/// input's major, and the minor `eventN` has.
fn stat_path(path: *const c_char, buf: *mut libc::stat, flags: c_int) -> c_int {
    // SAFETY: the caller's path and buffer, as the kernel takes them.
    let r = unsafe { libc::syscall(libc::SYS_newfstatat, libc::AT_FDCWD, path, buf, flags) };
    if r != 0 {
        return -1;
    }
    if let (Some(n), false) = (node(path), buf.is_null()) {
        // SAFETY: the buffer the kernel just filled.
        let st = unsafe { &mut *buf };
        if st.st_mode & libc::S_IFMT == libc::S_IFREG && st.st_size > 0 {
            st.st_mode = libc::S_IFCHR | 0o660;
            st.st_rdev = libc::makedev(13, 64 + n);
        }
    }
    0
}

/// # Safety
/// Called as libc's `stat`.
#[allow(unknown_lints, invalid_runtime_symbol_definitions)]
#[no_mangle]
pub unsafe extern "C" fn stat(path: *const c_char, buf: *mut libc::stat) -> c_int {
    stat_path(path, buf, 0)
}

/// # Safety
/// Called as libc's `stat64`, whose buffer is `stat`'s on 64-bit Linux.
#[allow(unknown_lints, invalid_runtime_symbol_definitions)]
#[no_mangle]
pub unsafe extern "C" fn stat64(path: *const c_char, buf: *mut libc::stat) -> c_int {
    stat_path(path, buf, 0)
}

/// # Safety
/// Called as glibc's `__xstat` (what `stat` was before 2.33).
#[no_mangle]
pub unsafe extern "C" fn __xstat(_ver: c_int, path: *const c_char, buf: *mut libc::stat) -> c_int {
    stat_path(path, buf, 0)
}

/// # Safety
/// Called as glibc's `__xstat64`.
#[no_mangle]
pub unsafe extern "C" fn __xstat64(
    _ver: c_int,
    path: *const c_char,
    buf: *mut libc::stat,
) -> c_int {
    stat_path(path, buf, 0)
}
