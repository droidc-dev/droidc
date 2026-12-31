//! The exported C symbols: `open` and its relatives (a marker in place of a missing
//! `/dev/udmabuf`), `ioctl` (the udmabuf requests on a marker) and `epoll_ctl` (an eventfd in place
//! of a file epoll refuses).
//!
//! Variadic libc functions (`open`, `openat`, `ioctl`) cannot be defined in stable Rust, so they are
//! declared with their fixed arguments, the optional one included (as in cgshim and usbshim). On
//! x86_64, aarch64 and 32-bit ARM Linux a variadic call passes integer arguments exactly like a fixed one.
//!
//! Nothing here allocates: every `open`, `ioctl` and `epoll_ctl` of the process passes through
//! (see droidc #221 for what an allocation in such a place costs).

use crate::poll::{Entry, Table};
use crate::udmabuf::{self, Create, ExportSyncFile, Item, ListHead};
use libc::{c_char, c_int, c_ulong, mode_t};
use std::ffi::CStr;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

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
    // SAFETY: __errno_location is the calling thread's errno.
    unsafe { *libc::__errno_location() }
}

fn set_errno(e: c_int) {
    // SAFETY: as in `errno`.
    unsafe { *libc::__errno_location() = e };
}

fn fail(e: c_int) -> c_int {
    set_errno(e);
    -1
}

fn trace(msg: std::fmt::Arguments) {
    static T: OnceLock<bool> = OnceLock::new();
    if *T.get_or_init(|| std::env::var_os("BUFSHIM_TRACE").is_some()) {
        let _ = writeln!(std::io::stderr(), "bufshim: {msg}");
    }
}

/// The device path: `/dev/udmabuf`, or `BUFSHIM_UDMABUF` for tests.
///
/// Read only once an open has failed, so a process that never asks for the device never gets here.
fn device() -> &'static [u8] {
    static D: OnceLock<Option<Vec<u8>>> = OnceLock::new();
    D.get_or_init(|| {
        std::env::var_os("BUFSHIM_UDMABUF")
            .filter(|v| !v.is_empty())
            .map(|v| v.as_bytes().to_vec())
    })
    .as_deref()
    .unwrap_or(udmabuf::DEVICE)
}

/// A marker file: a sealed memfd holding [`udmabuf::MAGIC`].
fn marker(flags: c_int) -> c_int {
    let cloexec = if flags & libc::O_CLOEXEC != 0 {
        libc::MFD_CLOEXEC
    } else {
        0
    };
    // SAFETY: a NUL-terminated name.
    let fd = unsafe {
        libc::memfd_create(
            c"droidc-udmabuf".as_ptr(),
            cloexec | libc::MFD_ALLOW_SEALING,
        )
    };
    if fd < 0 {
        return -1;
    }
    let magic = udmabuf::MAGIC;
    // SAFETY: `fd` is ours; the buffer is `magic`.
    let n = unsafe { libc::write(fd, magic.as_ptr().cast(), magic.len()) };
    if n != magic.len() as isize {
        // SAFETY: `fd` is ours.
        unsafe { libc::close(fd) };
        return fail(libc::ENOENT);
    }
    // Nobody can turn the marker into something else, or another file into a marker by accident.
    // SAFETY: `fd` is ours.
    unsafe {
        libc::fcntl(
            fd,
            libc::F_ADD_SEALS,
            libc::F_SEAL_WRITE | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL,
        )
    };
    fd
}

/// Whether `fd` is a [`marker`].
fn is_marker(fd: c_int) -> bool {
    let mut buf = [0u8; 17];
    // SAFETY: `buf` is 17 bytes; pread on any fd is harmless (a device fails with ESPIPE).
    let n = unsafe { libc::pread(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
    if n != udmabuf::MAGIC.len() as isize || buf[..16] != udmabuf::MAGIC[..] {
        return false;
    }
    // SAFETY: fcntl on any fd.
    let seals = unsafe { libc::fcntl(fd, libc::F_GET_SEALS) };
    seals >= 0 && seals & libc::F_SEAL_WRITE != 0
}

/// What every open export returns: the real result `r`, unless the device is missing, in which case
/// a marker takes its place.
fn stand_in(path: *const c_char, flags: c_int, r: c_int) -> c_int {
    if r >= 0 || path.is_null() {
        return r;
    }
    let e = errno();
    if !udmabuf::unavailable(e) {
        return r;
    }
    // SAFETY: `path` is the caller's NUL-terminated argument to an open function.
    let p = unsafe { CStr::from_ptr(path) }.to_bytes();
    // Cheap test first: `device()` reads the environment once.
    if !p.ends_with(b"udmabuf") || p != device() {
        return r;
    }
    let fd = marker(flags);
    if fd < 0 {
        trace(format_args!("no marker: errno {}", errno()));
        return fail(e);
    }
    trace(format_args!("open: marker fd {fd} (the device: errno {e})"));
    fd
}

type OpenFn = unsafe extern "C" fn(*const c_char, c_int, mode_t) -> c_int;
type OpenAtFn = unsafe extern "C" fn(c_int, *const c_char, c_int, mode_t) -> c_int;
type Open2Fn = unsafe extern "C" fn(*const c_char, c_int) -> c_int;
type OpenAt2Fn = unsafe extern "C" fn(c_int, *const c_char, c_int) -> c_int;

macro_rules! export_open {
    ($sym:ident, $name:literal) => {
        /// # Safety
        /// Called as libc's `open`; `path` is a NUL-terminated string.
        // The mode is a fixed argument (see the module docs). rustc's
        // `invalid_runtime_symbol_definitions` flags that for symbols std itself calls; the preload
        // tests exercise it. The lint is newer than some toolchains, hence `unknown_lints`.
        #[allow(unknown_lints, invalid_runtime_symbol_definitions)]
        #[no_mangle]
        pub unsafe extern "C" fn $sym(path: *const c_char, flags: c_int, mode: mode_t) -> c_int {
            let Some(real) = real!($name, OpenFn) else {
                return fail(libc::ENOSYS);
            };
            // SAFETY: the real function, with the caller's arguments.
            let r = unsafe { real(path, flags, mode) };
            stand_in(path, flags, r)
        }
    };
}

// Only an absolute path names the device; `openat` is here for callers that pass one with a dirfd.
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
            // SAFETY: the real function, with the caller's arguments.
            let r = unsafe { real(dirfd, path, flags, mode) };
            stand_in(path, flags, r)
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
            // SAFETY: the real function, with the caller's arguments.
            let r = unsafe { real(path, flags) };
            stand_in(path, flags, r)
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
            // SAFETY: the real function, with the caller's arguments.
            let r = unsafe { real(dirfd, path, flags) };
            stand_in(path, flags, r)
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

/// The memfd `memfd` under a new descriptor, if the request is for all of it.
fn whole_memfd(memfd: u32, offset: u64, size: u64, flags: u32) -> c_int {
    let Ok(memfd) = c_int::try_from(memfd) else {
        return fail(libc::EBADF);
    };
    // SAFETY: an all-zero stat is a valid out-buffer.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstat on the caller's fd.
    if unsafe { libc::fstat(memfd, &mut st) } != 0 {
        return -1;
    }
    // SAFETY: sysconf has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(1) as u64;
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG
        || !udmabuf::whole(offset, size, st.st_size as u64, page)
    {
        trace(format_args!(
            "create: refused (offset {offset}, size {size} of {})",
            st.st_size
        ));
        return fail(libc::EINVAL);
    }
    let cmd = if flags & udmabuf::FLAGS_CLOEXEC != 0 {
        libc::F_DUPFD_CLOEXEC
    } else {
        libc::F_DUPFD
    };
    // SAFETY: duplicating the caller's fd.
    let fd = unsafe { libc::fcntl(memfd, cmd, 0) };
    trace(format_args!("create: memfd {memfd} handed out as fd {fd}"));
    fd
}

type IoctlFn = unsafe extern "C" fn(c_int, c_ulong, usize) -> c_int;

/// # Safety
/// Called as libc's `ioctl`; `arg` is what the request takes.
#[no_mangle]
pub unsafe extern "C" fn ioctl(fd: c_int, request: c_ulong, arg: usize) -> c_int {
    let real = real!("ioctl", IoctlFn);
    // SAFETY: the caller's arguments.
    unsafe { ioctl_with(real, fd, request, arg) }
}

/// What a 32-bit program built for 64-bit time calls in place of `ioctl` (glibc renames it there), as
/// Debian's armhf programs are.
///
/// # Safety
/// As [`ioctl`].
#[cfg(target_pointer_width = "32")]
#[no_mangle]
pub unsafe extern "C" fn __ioctl_time64(fd: c_int, request: c_ulong, arg: usize) -> c_int {
    let real = real!("__ioctl_time64", IoctlFn).or_else(|| real!("ioctl", IoctlFn));
    // SAFETY: the caller's arguments.
    unsafe { ioctl_with(real, fd, request, arg) }
}

/// # Safety
/// As [`ioctl`]; `real` is libc's function for the name the caller used.
unsafe fn ioctl_with(real: Option<IoctlFn>, fd: c_int, request: c_ulong, arg: usize) -> c_int {
    let req = request;
    if (req == udmabuf::CREATE || req == udmabuf::CREATE_LIST) && arg != 0 && is_marker(fd) {
        if req == udmabuf::CREATE {
            // SAFETY: the request's argument is a `struct udmabuf_create`.
            let c = unsafe { std::ptr::read_unaligned(arg as *const Create) };
            return whole_memfd(c.memfd, c.offset, c.size, c.flags);
        }
        // SAFETY: the request's argument starts with a `struct udmabuf_create_list` head.
        let head = unsafe { std::ptr::read_unaligned(arg as *const ListHead) };
        if head.count != 1 {
            // Several memfds as one buffer; no single file holds that.
            return fail(libc::EINVAL);
        }
        // SAFETY: `count` items follow the head.
        let item = unsafe {
            std::ptr::read_unaligned((arg + std::mem::size_of::<ListHead>()) as *const Item)
        };
        return whole_memfd(item.memfd, item.offset, item.size, head.flags);
    }
    let Some(real) = real else {
        return fail(libc::ENOSYS);
    };
    // SAFETY: the real function, with the caller's arguments.
    let r = unsafe { real(fd, request, arg) };
    if r != 0
        && req == udmabuf::EXPORT_SYNC_FILE
        && arg != 0
        && errno() == libc::ENOTTY
        && is_handed_out(fd)
    {
        // SAFETY: the request's argument is a `struct dma_buf_export_sync_file`.
        return unsafe { export_sync_file(fd, arg as *mut ExportSyncFile) };
    }
    r
}

/// Whether `fd` can be a memfd this library handed out as a dma-buf: one that can't shrink, as the
/// kernel demands of a udmabuf's.
fn is_handed_out(fd: c_int) -> bool {
    // SAFETY: fcntl on any fd; it fails on what isn't a memfd.
    let seals = unsafe { libc::fcntl(fd, libc::F_GET_SEALS) };
    seals >= 0 && seals & libc::F_SEAL_SHRINK != 0 && !is_marker(fd)
}

/// A fence that has signalled, for `fd`: an eventfd that is readable and that nobody drains.
///
/// # Safety
/// `arg` is the caller's `struct dma_buf_export_sync_file`.
unsafe fn export_sync_file(fd: c_int, arg: *mut ExportSyncFile) -> c_int {
    // SAFETY: eventfd has no preconditions.
    let fence = unsafe { libc::eventfd(1, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if fence < 0 {
        return -1;
    }
    // SAFETY: as promised by the caller.
    unsafe {
        let mut a = std::ptr::read_unaligned(arg);
        a.fd = fence;
        std::ptr::write_unaligned(arg, a);
    }
    trace(format_args!("fence: eventfd {fence} for fd {fd}"));
    0
}

static TABLE: Mutex<Table> = Mutex::new(Table::new());

fn table() -> std::sync::MutexGuard<'static, Table> {
    TABLE.lock().unwrap_or_else(|e| e.into_inner())
}

fn is_regular_file(fd: c_int) -> bool {
    // SAFETY: an all-zero stat is a valid out-buffer.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstat on the caller's fd.
    unsafe { libc::fstat(fd, &mut st) == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFREG }
}

type EpollCtlFn = unsafe extern "C" fn(c_int, c_int, c_int, *mut libc::epoll_event) -> c_int;

/// # Safety
/// Called as libc's `epoll_ctl`.
#[no_mangle]
pub unsafe extern "C" fn epoll_ctl(
    epfd: c_int,
    op: c_int,
    fd: c_int,
    event: *mut libc::epoll_event,
) -> c_int {
    let Some(real) = real!("epoll_ctl", EpollCtlFn) else {
        return fail(libc::ENOSYS);
    };
    if op != libc::EPOLL_CTL_ADD {
        // A change to, or the removal of, something polled through a stand-in.
        let mut t = table();
        if let Some(eventfd) = t.get(epfd, fd) {
            // SAFETY: the real function on the eventfd registered in `fd`'s place.
            let r = unsafe { real(epfd, op, eventfd, event) };
            if op == libc::EPOLL_CTL_DEL {
                t.remove(epfd, fd);
                // SAFETY: the eventfd is ours.
                unsafe { libc::close(eventfd) };
            }
            return r;
        }
        drop(t);
        // SAFETY: the real function, with the caller's arguments.
        return unsafe { real(epfd, op, fd, event) };
    }
    // SAFETY: the real function, with the caller's arguments.
    let r = unsafe { real(epfd, op, fd, event) };
    if r == 0 || errno() != libc::EPERM || event.is_null() || !is_regular_file(fd) {
        return r;
    }
    let mut t = table();
    if let Some(stale) = t.remove(epfd, fd) {
        // The file polled under this number was closed without being removed.
        // SAFETY: the eventfd is ours; closing it also takes it out of the epoll instance.
        unsafe { libc::close(stale) };
    }
    if t.is_full() {
        return fail(libc::EPERM);
    }
    // Readable from the start: the buffer's contents are final already.
    // SAFETY: eventfd has no preconditions.
    let eventfd = unsafe { libc::eventfd(1, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if eventfd < 0 {
        return fail(libc::EPERM);
    }
    // SAFETY: `event` is the caller's, checked non-null.
    let mut ev = unsafe { std::ptr::read_unaligned(event) };
    // Once: nobody drains the eventfd, and a caller that closes the file without removing it must
    // not be woken forever.
    ev.events |= libc::EPOLLONESHOT as u32;
    // SAFETY: the real function on our eventfd and a copy of the caller's event.
    if unsafe { real(epfd, libc::EPOLL_CTL_ADD, eventfd, &mut ev) } != 0 {
        // SAFETY: the eventfd is ours.
        unsafe { libc::close(eventfd) };
        return fail(libc::EPERM);
    }
    t.insert(Entry { epfd, fd, eventfd });
    trace(format_args!(
        "epoll {epfd}: eventfd {eventfd} polled in place of file {fd}"
    ));
    0
}
