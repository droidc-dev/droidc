//! The exported C symbols: libc's opens, with [`answer`] in front.
//!
//! Variadic libc functions (`open`, `openat`) are declared with their fixed arguments, the mode included, as
//! in cgshim and usbshim (see there for why that works).

use crate::client::{self, Answer};
use crate::path::{self, Asked};
use libc::{c_char, c_int, mode_t};
use std::ffi::CStr;
use std::io::{Read, Seek, Write};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// The next definition of a libc function after this library's, resolved once.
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

fn errno() -> c_int {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn fail(e: c_int) -> c_int {
    // SAFETY: __errno_location is the calling thread's errno.
    unsafe { *libc::__errno_location() = e };
    -1
}

fn trace(pid: u32, asked: &str, answer: &Answer) {
    if client::tracing() {
        let _ = writeln!(std::io::stderr(), "procshim: {pid} {asked}: {answer:?}");
    }
}

/// Set once this process asked about a Flatpak. Until then `/proc/PID/status` is nobody's business: `ps`
/// and `top` read every process's.
static MET_ONE: AtomicBool = AtomicBool::new(false);

/// What an open returns: `r`, the real one's result, unless `path` is one of [`Asked`]. `again` opens
/// another path in its place, with the caller's flags.
///
/// # Safety
/// `path` is null or a NUL-terminated string.
unsafe fn answer(
    dirfd: c_int,
    path: *const c_char,
    flags: c_int,
    r: c_int,
    again: impl Fn(&CStr) -> c_int,
) -> c_int {
    if path.is_null() {
        return r;
    }
    // SAFETY: the caller's promise.
    let p = unsafe { CStr::from_ptr(path) }.to_bytes();
    let asked = if p.starts_with(b"/") {
        path::parse(p)
    } else if p == path::INFO && r < 0 && dirfd >= 0 {
        // In the directory that stands for a sandbox's root.
        let e = errno();
        let pid = process_of(dirfd);
        fail(e);
        pid.map(Asked::Info)
    } else {
        None
    };
    let Some(asked) = asked else { return r };
    if flags & libc::O_ACCMODE != libc::O_RDONLY {
        return r;
    }
    match asked {
        Asked::InitCgroup if r < 0 => init_cgroup(flags),
        Asked::InitCgroup => r,
        Asked::Status(_) if r < 0 || !MET_ONE.load(Ordering::Relaxed) => r,
        // No such process.
        Asked::Root(_) if r < 0 && matches!(errno(), libc::ENOENT | libc::ESRCH) => r,
        Asked::Status(pid) => status(pid, flags, r),
        Asked::Root(pid) => root(pid, r, again),
        Asked::Info(pid) => info(pid, flags, r, again),
    }
}

fn root(pid: u32, r: c_int, again: impl Fn(&CStr) -> c_int) -> c_int {
    let e = errno();
    let Some(answer) = client::identify(pid) else {
        return if r < 0 { fail(e) } else { r };
    };
    trace(pid, "root", &answer);
    if r >= 0 && matches!(answer, Answer::Guest) {
        return r;
    }
    close(r);
    match answer {
        Answer::Flatpak(_) => {
            MET_ONE.store(true, Ordering::Relaxed);
            // It has no `.flatpak-info`, so that opening one there comes back to us, and it stays this
            // process's when the pid is used again.
            let dir = std::ffi::CString::new(format!("/proc/{pid}")).unwrap_or_default();
            again(&dir)
        }
        // Android keeps its own root from apps.
        Answer::Guest => again(c"/"),
        Answer::Unknown => fail(libc::EACCES),
    }
}

fn info(pid: u32, flags: c_int, r: c_int, again: impl Fn(&CStr) -> c_int) -> c_int {
    let e = errno();
    let Some(answer) = client::identify(pid) else {
        return if r < 0 { fail(e) } else { r };
    };
    trace(pid, "info", &answer);
    close(r);
    match answer {
        Answer::Flatpak(fd) => {
            MET_ONE.store(true, Ordering::Relaxed);
            give(fd, flags)
        }
        // The guest's root, whatever the kernel's `/proc/PID/root` is.
        Answer::Guest => again(c"/.flatpak-info"),
        Answer::Unknown => fail(libc::EACCES),
    }
}

fn status(pid: u32, flags: c_int, r: c_int) -> c_int {
    let Some(answer @ Answer::Flatpak(_)) = client::identify(pid) else {
        return r;
    };
    trace(pid, "status", &answer);
    // SAFETY: the descriptor the real open just returned, which nothing else has seen yet.
    let mut real = unsafe { std::fs::File::from_raw_fd(r) };
    let mut text = Vec::new();
    let copy = real
        .read_to_end(&mut text)
        .and_then(|_| in_memory(c"status", &path::two_pids(&String::from_utf8_lossy(&text))));
    match copy {
        Ok(copy) => give(copy.into(), flags),
        Err(_) => {
            let _ = real.rewind();
            real.into_raw_fd()
        }
    }
}

/// Android hides process 1 (`hidepid=2` on `/proc`). libsystemd reads its cgroup to learn where the tree
/// starts before it looks for a unit, so without it "in no unit" becomes "No such process". GNOME Shell
/// takes that for a failure, and leaves an X server that answers nobody (#342).
fn init_cgroup(flags: c_int) -> c_int {
    let e = errno();
    if !matches!(e, libc::ENOENT | libc::ESRCH | libc::EACCES | libc::EPERM) {
        return -1;
    }
    match in_memory(c"cgroup", path::INIT_CGROUP) {
        Ok(f) => {
            if client::tracing() {
                let _ = writeln!(
                    std::io::stderr(),
                    "procshim: 1 cgroup: {:?}",
                    path::INIT_CGROUP
                );
            }
            give(f.into(), flags)
        }
        Err(_) => fail(e),
    }
}

/// A file that holds `text`, at its start.
fn in_memory(name: &CStr, text: &str) -> std::io::Result<std::fs::File> {
    // SAFETY: a NUL-terminated name and flags.
    let fd = unsafe { libc::syscall(libc::SYS_memfd_create, name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a new descriptor of ours.
    let mut f = unsafe { std::fs::File::from_raw_fd(fd as c_int) };
    f.write_all(text.as_bytes())?;
    f.rewind()?;
    Ok(f)
}

fn close(fd: c_int) {
    if fd >= 0 {
        // SAFETY: the descriptor the real open just returned, which nothing else has seen yet.
        unsafe { libc::close(fd) };
    }
}

/// Hands a descriptor of ours, which are close-on-exec, to the caller.
fn give(fd: OwnedFd, flags: c_int) -> c_int {
    if flags & libc::O_CLOEXEC == 0 {
        // SAFETY: a descriptor we own.
        unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, 0) };
    }
    fd.into_raw_fd()
}

/// The process whose `/proc/PID` directory `fd` is.
fn process_of(fd: c_int) -> Option<u32> {
    let mut link = *b"/proc/self/fd/\0\0\0\0\0\0\0\0\0\0\0\0";
    write!(&mut link[14..25], "{fd}").ok()?;
    let mut target = [0u8; 32];
    // SAFETY: a NUL-terminated path and a buffer of the size given.
    let n = unsafe {
        libc::readlink(
            link.as_ptr().cast(),
            target.as_mut_ptr().cast(),
            target.len(),
        )
    };
    path::process_dir(target.get(..usize::try_from(n).ok()?)?)
}

type OpenFn = unsafe extern "C" fn(*const c_char, c_int, mode_t) -> c_int;
type OpenAtFn = unsafe extern "C" fn(c_int, *const c_char, c_int, mode_t) -> c_int;
type Open2Fn = unsafe extern "C" fn(*const c_char, c_int) -> c_int;
type OpenAt2Fn = unsafe extern "C" fn(c_int, *const c_char, c_int) -> c_int;

macro_rules! export_open {
    ($sym:ident, $name:literal) => {
        /// # Safety
        /// Called as libc's `open`; `path` is a NUL-terminated string.
        // As in usbshim: rustc flags definitions of symbols std itself calls.
        #[allow(unknown_lints, invalid_runtime_symbol_definitions)]
        #[no_mangle]
        pub unsafe extern "C" fn $sym(path: *const c_char, flags: c_int, mode: mode_t) -> c_int {
            let Some(real) = real!($name, OpenFn) else {
                return fail(libc::ENOSYS);
            };
            // SAFETY: the real function, with the caller's arguments or a path of ours.
            unsafe {
                let r = real(path, flags, mode);
                answer(libc::AT_FDCWD, path, flags, r, |p| {
                    real(p.as_ptr(), flags, mode)
                })
            }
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
                return fail(libc::ENOSYS);
            };
            // SAFETY: the real function, with the caller's arguments or a path of ours.
            unsafe {
                let r = real(dirfd, path, flags, mode);
                answer(dirfd, path, flags, r, |p| {
                    real(libc::AT_FDCWD, p.as_ptr(), flags, mode)
                })
            }
        }
    };
}

// The fortified forms `_FORTIFY_SOURCE` builds call when the flags are known to need no mode.
macro_rules! export_open_2 {
    ($sym:ident, $name:literal) => {
        /// # Safety
        /// Called as glibc's `__open_2`; `path` is a NUL-terminated string.
        #[no_mangle]
        pub unsafe extern "C" fn $sym(path: *const c_char, flags: c_int) -> c_int {
            let Some(real) = real!($name, Open2Fn) else {
                return fail(libc::ENOSYS);
            };
            // SAFETY: the real function, with the caller's arguments or a path of ours.
            unsafe {
                let r = real(path, flags);
                answer(libc::AT_FDCWD, path, flags, r, |p| real(p.as_ptr(), flags))
            }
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
                return fail(libc::ENOSYS);
            };
            // SAFETY: the real function, with the caller's arguments or a path of ours.
            unsafe {
                let r = real(dirfd, path, flags);
                answer(dirfd, path, flags, r, |p| {
                    real(libc::AT_FDCWD, p.as_ptr(), flags)
                })
            }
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

type FopenFn = unsafe extern "C" fn(*const c_char, *const c_char) -> *mut libc::FILE;

// glibc's `fopen` doesn't come back through `open`. Of the files here only the cgroup is read with it, by
// libsystemd.
macro_rules! export_fopen {
    ($sym:ident, $name:literal) => {
        /// # Safety
        /// Called as libc's `fopen`; `path` and `mode` are NUL-terminated strings.
        #[no_mangle]
        pub unsafe extern "C" fn $sym(path: *const c_char, mode: *const c_char) -> *mut libc::FILE {
            let Some(real) = real!($name, FopenFn) else {
                fail(libc::ENOSYS);
                return std::ptr::null_mut();
            };
            // SAFETY: the real function, with the caller's arguments.
            let f = unsafe { real(path, mode) };
            if !f.is_null() || path.is_null() || mode.is_null() {
                return f;
            }
            // SAFETY: the caller's promise.
            let (p, m) = unsafe { (CStr::from_ptr(path), CStr::from_ptr(mode).to_bytes()) };
            if path::parse(p.to_bytes()) != Some(Asked::InitCgroup)
                || !m.starts_with(b"r")
                || m.contains(&b'+')
            {
                return f;
            }
            let cloexec = if m.contains(&b'e') {
                libc::O_CLOEXEC
            } else {
                0
            };
            let fd = init_cgroup(cloexec);
            if fd < 0 {
                return f;
            }
            // SAFETY: a descriptor nothing else has, for reading.
            let f = unsafe { libc::fdopen(fd, c"r".as_ptr()) };
            if f.is_null() {
                close(fd);
            }
            f
        }
    };
}

export_fopen!(fopen, "fopen");
export_fopen!(fopen64, "fopen64");
