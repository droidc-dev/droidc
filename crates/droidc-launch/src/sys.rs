//! Raw system calls and the few kernel constants the launcher needs.
//!
//! Every call the launcher makes goes through [`raw`], so its instruction is inside the launcher's own
//! image. The launcher's seccomp filter lets calls from that address range through and traps the same
//! calls from anywhere else (see `filter.rs`).

use core::arch::asm;

pub const AT_FDCWD: isize = -100;
pub const AT_SYMLINK_NOFOLLOW: usize = 0x100;
pub const AT_REMOVEDIR: usize = 0x200;
pub const AT_SYMLINK_FOLLOW: usize = 0x400;
pub const AT_EMPTY_PATH: usize = 0x1000;

pub const O_CREAT: usize = 0o100;
pub const O_EXCL: usize = 0o200;
/// The bit of `O_TMPFILE` that is not `O_DIRECTORY`.
pub const O_TMPFILE_BIT: usize = 0o20000000;
pub const O_CLOEXEC: usize = 0o2000000;
#[cfg(target_arch = "x86_64")]
pub const O_NOFOLLOW: usize = 0o400000;
#[cfg(target_arch = "aarch64")]
pub const O_NOFOLLOW: usize = 0o100000;
#[cfg(target_arch = "x86_64")]
pub const O_DIRECTORY: usize = 0o200000;
#[cfg(target_arch = "aarch64")]
pub const O_DIRECTORY: usize = 0o40000;
pub const O_PATH: usize = 0o10000000;

pub const EPERM: isize = 1;
pub const ENOENT: isize = 2;
pub const EIO: isize = 5;
pub const ENOEXEC: isize = 8;
pub const ENOMEM: isize = 12;
pub const EACCES: isize = 13;
pub const EEXIST: isize = 17;
pub const ENOTDIR: isize = 20;
pub const EINVAL: isize = 22;
pub const ERANGE: isize = 34;
pub const ENAMETOOLONG: isize = 36;
pub const ENOSYS: isize = 38;
pub const ELOOP: isize = 40;
pub const EXDEV: isize = 18;
pub const EMLINK: isize = 31;
pub const EOPNOTSUPP: isize = 95;

pub const SIGSYS: usize = 31;
pub const PATH_MAX: usize = 4096;

/// One system call. A negative result is `-errno`.
///
/// # Safety
/// As for the call itself: the arguments must be what the kernel expects for `nr`.
#[inline(always)]
pub unsafe fn raw(nr: usize, a: [usize; 6]) -> isize {
    let ret: isize;
    #[cfg(target_arch = "x86_64")]
    // SAFETY: the x86-64 system call convention; rcx and r11 are clobbered by the instruction.
    unsafe {
        asm!("syscall", inlateout("rax") nr as isize => ret, in("rdi") a[0], in("rsi") a[1], in("rdx") a[2],
            in("r10") a[3], in("r8") a[4], in("r9") a[5], out("rcx") _, out("r11") _, options(nostack));
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: the arm64 system call convention.
    unsafe {
        asm!("svc 0", in("x8") nr, inlateout("x0") a[0] as isize => ret, in("x1") a[1], in("x2") a[2],
            in("x3") a[3], in("x4") a[4], in("x5") a[5], options(nostack));
    }
    ret
}

/// Length of a NUL-terminated string, at most `max`.
///
/// # Safety
/// `p` must be readable up to its NUL or for `max` bytes.
pub unsafe fn strnlen(p: *const u8, max: usize) -> usize {
    let mut n = 0;
    // SAFETY: the caller's guarantee.
    while n < max && unsafe { *p.add(n) } != 0 {
        n += 1;
    }
    n
}

/// A NUL-terminated string as a slice without its NUL, or `None` when it is longer than a path may be.
///
/// # Safety
/// `p` must be a readable NUL-terminated string.
pub unsafe fn cstr<'a>(p: *const u8) -> Option<&'a [u8]> {
    // SAFETY: the caller's guarantee.
    let n = unsafe { strnlen(p, PATH_MAX) };
    // SAFETY: `n` bytes were just read.
    (n < PATH_MAX).then(|| unsafe { core::slice::from_raw_parts(p, n) })
}

/// One of the strings the kernel handed this process: an argument or an environment entry, whole.
/// These have no bound a path has (the options a launcher passes to the next one are thousands of
/// bytes in one argument), so nothing here may cut one short or take a long one for an empty one.
///
/// # Safety
/// `p` must be a readable NUL-terminated string.
pub unsafe fn word<'a>(p: *const u8) -> &'a [u8] {
    // SAFETY: the caller's guarantee.
    unsafe { core::slice::from_raw_parts(p, strnlen(p, usize::MAX)) }
}

/// Writes to standard error; for the launcher's own failures.
pub fn eprint(parts: &[&[u8]]) {
    for p in parts {
        // SAFETY: a write of a valid slice.
        unsafe { raw(crate::nr::WRITE, [2, p.as_ptr() as usize, p.len(), 0, 0, 0]) };
    }
}

/// Decimal digits of `n` into `buf`, returning the slice used.
pub fn utoa(mut n: usize, buf: &mut [u8; 20]) -> &[u8] {
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    &buf[i..]
}
