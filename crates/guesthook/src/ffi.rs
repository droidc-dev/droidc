//! The exported libc replacements. All of this crate's unsafe code is here.

use crate::{result, AT_DROIDC_ENTRY};
use libc::{c_char, c_int, c_long, c_uint, c_void, gid_t, mode_t, size_t, ssize_t, uid_t};
use std::sync::atomic::{AtomicUsize, Ordering};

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

type Entry = unsafe extern "C" fn(usize, usize, usize, usize, usize, usize, usize) -> isize;

const UNKNOWN: usize = 1;
static ENTRY: AtomicUsize = AtomicUsize::new(UNKNOWN);
/// Calls answered by the dispatcher, for `DROIDC_GUESTHOOK_STATS`.
static CALLS: AtomicUsize = AtomicUsize::new(0);

fn entry() -> Option<Entry> {
    let mut p = ENTRY.load(Ordering::Relaxed);
    if p == UNKNOWN {
        // SAFETY: getauxval only reads the process's auxiliary vector; 0 when the entry is absent.
        p = unsafe { libc::getauxval(AT_DROIDC_ENTRY) } as usize;
        ENTRY.store(p, Ordering::Relaxed);
    }
    // SAFETY: the launcher put its dispatcher's address there, and it has this signature.
    (p != 0).then(|| unsafe { std::mem::transmute::<usize, Entry>(p) })
}

/// Asks the dispatcher for system call `nr`; libc's convention on return.
unsafe fn ask(e: Entry, nr: c_long, a: [usize; 6]) -> isize {
    CALLS.fetch_add(1, Ordering::Relaxed);
    // SAFETY: the caller's arguments are those of system call `nr`.
    match result(unsafe { e(nr as usize, a[0], a[1], a[2], a[3], a[4], a[5]) }) {
        Ok(v) => v,
        Err(errno) => {
            // SAFETY: __errno_location is the calling thread's errno.
            unsafe { *libc::__errno_location() = errno };
            -1
        }
    }
}

const CWD: usize = libc::AT_FDCWD as usize;

/// # Safety
/// As for open(2). The mode is read only when the flags call for one, as libc does.
// The mode is a fixed argument here and a variadic one in C: on arm64 and x86-64 a caller passes it
// in the same register either way, and it is read only when the flags call for it. rustc's
// `invalid_runtime_symbol_definitions` flags that for symbols std itself calls; the preload tests
// exercise it. The lint is newer than some toolchains, hence `unknown_lints`.
#[allow(unknown_lints, invalid_runtime_symbol_definitions)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn open(path: *const c_char, flags: c_int, mode: mode_t) -> c_int {
    // SAFETY: forwarded as given.
    unsafe { openat(libc::AT_FDCWD, path, flags, mode) }
}

/// # Safety
/// As for open64(3).
// The mode is a fixed argument here and a variadic one in C: on arm64 and x86-64 a caller passes it
// in the same register either way, and it is read only when the flags call for it. rustc's
// `invalid_runtime_symbol_definitions` flags that for symbols std itself calls; the preload tests
// exercise it. The lint is newer than some toolchains, hence `unknown_lints`.
#[allow(unknown_lints, invalid_runtime_symbol_definitions)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn open64(path: *const c_char, flags: c_int, mode: mode_t) -> c_int {
    // SAFETY: forwarded as given. On a 64-bit machine O_LARGEFILE changes nothing.
    unsafe { openat(libc::AT_FDCWD, path, flags, mode) }
}

/// # Safety
/// As for openat(2).
// The mode is a fixed argument here and a variadic one in C: on arm64 and x86-64 a caller passes it
// in the same register either way, and it is read only when the flags call for it. rustc's
// `invalid_runtime_symbol_definitions` flags that for symbols std itself calls; the preload tests
// exercise it. The lint is newer than some toolchains, hence `unknown_lints`.
#[allow(unknown_lints, invalid_runtime_symbol_definitions)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn openat(
    dirfd: c_int,
    path: *const c_char,
    flags: c_int,
    mode: mode_t,
) -> c_int {
    let mode = if flags & libc::O_CREAT != 0 || flags & libc::O_TMPFILE == libc::O_TMPFILE {
        mode
    } else {
        0
    };
    match entry() {
        // SAFETY: openat's own arguments.
        Some(e) => unsafe {
            ask(
                e,
                libc::SYS_openat,
                [
                    dirfd as usize,
                    path as usize,
                    flags as usize,
                    mode as usize,
                    0,
                    0,
                ],
            ) as c_int
        },
        None => match real!(
            "openat",
            unsafe extern "C" fn(c_int, *const c_char, c_int, mode_t) -> c_int
        ) {
            // SAFETY: libc's openat with the caller's arguments.
            Some(f) => unsafe { f(dirfd, path, flags, mode) },
            None => -1,
        },
    }
}

/// # Safety
/// As for openat64(3).
// The mode is a fixed argument here and a variadic one in C: on arm64 and x86-64 a caller passes it
// in the same register either way, and it is read only when the flags call for it. rustc's
// `invalid_runtime_symbol_definitions` flags that for symbols std itself calls; the preload tests
// exercise it. The lint is newer than some toolchains, hence `unknown_lints`.
#[allow(unknown_lints, invalid_runtime_symbol_definitions)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn openat64(
    dirfd: c_int,
    path: *const c_char,
    flags: c_int,
    mode: mode_t,
) -> c_int {
    // SAFETY: forwarded as given.
    unsafe { openat(dirfd, path, flags, mode) }
}

/// stat, lstat and fstatat in one: all are newfstatat to the kernel.
unsafe fn stat_at(dirfd: c_int, path: *const c_char, buf: *mut libc::stat, flags: c_int) -> c_int {
    match entry() {
        // SAFETY: newfstatat's own arguments.
        Some(e) => unsafe {
            ask(
                e,
                libc::SYS_newfstatat,
                [
                    dirfd as usize,
                    path as usize,
                    buf as usize,
                    flags as usize,
                    0,
                    0,
                ],
            ) as c_int
        },
        // SAFETY: the same call made directly; nothing traps it outside the launcher.
        None => unsafe { libc::syscall(libc::SYS_newfstatat, dirfd, path, buf, flags) as c_int },
    }
}

macro_rules! stat_family {
    ($($stat:ident $lstat:ident $fstatat:ident $fstat:ident;)*) => {$(
        /// # Safety
        /// As for stat(2).
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $stat(path: *const c_char, buf: *mut libc::stat) -> c_int {
            // SAFETY: the caller's arguments.
            unsafe { stat_at(libc::AT_FDCWD, path, buf, 0) }
        }

        /// # Safety
        /// As for lstat(2).
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $lstat(path: *const c_char, buf: *mut libc::stat) -> c_int {
            // SAFETY: the caller's arguments.
            unsafe { stat_at(libc::AT_FDCWD, path, buf, libc::AT_SYMLINK_NOFOLLOW) }
        }

        /// # Safety
        /// As for fstatat(2).
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $fstatat(dirfd: c_int, path: *const c_char, buf: *mut libc::stat, flags: c_int) -> c_int {
            // SAFETY: the caller's arguments.
            unsafe { stat_at(dirfd, path, buf, flags) }
        }

        /// # Safety
        /// As for fstat(2).
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $fstat(fd: c_int, buf: *mut libc::stat) -> c_int {
            // SAFETY: an empty path with AT_EMPTY_PATH is fstat.
            unsafe { stat_at(fd, c"".as_ptr(), buf, libc::AT_EMPTY_PATH) }
        }
    )*};
}

// On a 64-bit machine the 64 variants are the same functions.
stat_family! {
    stat lstat fstatat fstat;
    stat64 lstat64 fstatat64 fstat64;
}

// What programs built against glibc before 2.33 call instead: the same, behind a version number.
/// # Safety
/// As for stat(2).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __xstat(_ver: c_int, path: *const c_char, buf: *mut libc::stat) -> c_int {
    // SAFETY: the caller's arguments.
    unsafe { stat_at(libc::AT_FDCWD, path, buf, 0) }
}

/// # Safety
/// As for lstat(2).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __lxstat(_ver: c_int, path: *const c_char, buf: *mut libc::stat) -> c_int {
    // SAFETY: the caller's arguments.
    unsafe { stat_at(libc::AT_FDCWD, path, buf, libc::AT_SYMLINK_NOFOLLOW) }
}

/// # Safety
/// As for fstatat(2).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __fxstatat(
    _ver: c_int,
    dirfd: c_int,
    path: *const c_char,
    buf: *mut libc::stat,
    flags: c_int,
) -> c_int {
    // SAFETY: the caller's arguments.
    unsafe { stat_at(dirfd, path, buf, flags) }
}

/// # Safety
/// As for fstat(2).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __fxstat(_ver: c_int, fd: c_int, buf: *mut libc::stat) -> c_int {
    // SAFETY: an empty path with AT_EMPTY_PATH is fstat.
    unsafe { stat_at(fd, c"".as_ptr(), buf, libc::AT_EMPTY_PATH) }
}

/// # Safety
/// As for statx(2).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn statx(
    dirfd: c_int,
    path: *const c_char,
    flags: c_int,
    mask: c_uint,
    buf: *mut c_void,
) -> c_int {
    let a = [
        dirfd as usize,
        path as usize,
        flags as usize,
        mask as usize,
        buf as usize,
        0,
    ];
    match entry() {
        // SAFETY: statx's own arguments.
        Some(e) => unsafe { ask(e, libc::SYS_statx, a) as c_int },
        // SAFETY: the same call made directly.
        None => unsafe { libc::syscall(libc::SYS_statx, dirfd, path, flags, mask, buf) as c_int },
    }
}

/// # Safety
/// As for access(2).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn access(path: *const c_char, mode: c_int) -> c_int {
    match entry() {
        // SAFETY: faccessat's own arguments.
        Some(e) => unsafe {
            ask(
                e,
                libc::SYS_faccessat,
                [CWD, path as usize, mode as usize, 0, 0, 0],
            ) as c_int
        },
        // SAFETY: the same call made directly.
        None => unsafe { libc::syscall(libc::SYS_faccessat, libc::AT_FDCWD, path, mode) as c_int },
    }
}

/// # Safety
/// As for readlink(2).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn readlink(path: *const c_char, buf: *mut c_char, len: size_t) -> ssize_t {
    // SAFETY: forwarded as given.
    unsafe { readlinkat(libc::AT_FDCWD, path, buf, len) }
}

/// # Safety
/// As for readlinkat(2).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn readlinkat(
    dirfd: c_int,
    path: *const c_char,
    buf: *mut c_char,
    len: size_t,
) -> ssize_t {
    match entry() {
        // SAFETY: readlinkat's own arguments.
        Some(e) => unsafe {
            ask(
                e,
                libc::SYS_readlinkat,
                [dirfd as usize, path as usize, buf as usize, len, 0, 0],
            )
        },
        // SAFETY: the same call made directly.
        None => unsafe { libc::syscall(libc::SYS_readlinkat, dirfd, path, buf, len) as ssize_t },
    }
}

macro_rules! ids {
    ($($name:ident $nr:ident $ty:ty;)*) => {$(
        /// The guest's id, as the launcher was told to show it.
        #[unsafe(no_mangle)]
        pub extern "C" fn $name() -> $ty {
            match entry() {
                // SAFETY: the call takes no arguments.
                Some(e) => unsafe { ask(e, libc::$nr, [0; 6]) as $ty },
                // SAFETY: as above.
                None => unsafe { libc::syscall(libc::$nr) as $ty },
            }
        }
    )*};
}

ids! {
    getuid SYS_getuid uid_t;
    geteuid SYS_geteuid uid_t;
    getgid SYS_getgid gid_t;
    getegid SYS_getegid gid_t;
}

/// With `DROIDC_GUESTHOOK_STATS` naming a file, appends at exit how many calls took the short cut:
/// the way to see that the library is loaded and reached. A file and not standard error, which
/// programs such as coreutils have closed by the time a library's destructors run.
extern "C" fn report() {
    // SAFETY: getenv with a NUL-terminated name, at exit, when nothing else changes the environment.
    let path = unsafe { libc::getenv(c"DROIDC_GUESTHOOK_STATS".as_ptr()) };
    if path.is_null() {
        return;
    }
    let text = format!(
        "guesthook: {} calls answered without a trap\n",
        CALLS.load(Ordering::Relaxed)
    );
    // SAFETY: the kernel's own openat (through the launcher's trap when there is one), then a write
    // of a valid buffer.
    unsafe {
        let flags = libc::O_WRONLY | libc::O_APPEND | libc::O_CREAT | libc::O_CLOEXEC;
        let fd = libc::syscall(libc::SYS_openat, libc::AT_FDCWD, path, flags, 0o644) as c_int;
        if fd >= 0 {
            libc::write(fd, text.as_ptr().cast(), text.len());
            libc::close(fd);
        }
    }
}

#[used]
#[unsafe(link_section = ".fini_array")]
static REPORT: extern "C" fn() = report;
