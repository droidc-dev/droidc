//! A short cut for the calls a guest makes most.
//!
//! Under the direct launcher (`crates/droidc-launch`) a seccomp filter traps every system call that
//! takes a path, and the launcher answers it from its SIGSYS handler. That is correct for every
//! program, static ones and Go included, and costs a signal per call. This library is preloaded into
//! glibc programs and replaces the libc functions behind most of those calls (`open`, `stat`,
//! `access`, `readlink`, `getuid` and their variants) with ones that call the launcher's dispatcher
//! directly. Nothing is decided here: the dispatcher is the same code the handler runs.
//!
//! The launcher passes the dispatcher's address in the auxiliary vector. Without that entry (the
//! library was preloaded into a program that is not running under the launcher) every function
//! here hands over to libc's own.
//!
//! Not kept: these replacements are not cancellation points, where glibc's `open` is.

#[cfg(not(test))]
mod ffi;

/// The auxiliary vector entry that carries the dispatcher ("droi"); `droidc-launch` writes it.
pub const AT_DROIDC_ENTRY: libc::c_ulong = 0x6472_6f69;

/// A dispatcher result the way a libc function reports it: the value, or the errno to set before
/// returning -1. The dispatcher answers like the kernel, with `-errno` in the last page of values.
pub fn result(r: isize) -> Result<isize, libc::c_int> {
    if (-4095..0).contains(&r) {
        Err(-r as libc::c_int)
    } else {
        Ok(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_follow_the_kernels_convention() {
        assert_eq!(result(0), Ok(0));
        assert_eq!(result(7), Ok(7));
        assert_eq!(result(-2), Err(libc::ENOENT));
        assert_eq!(result(-4095), Err(4095));
        // A pointer-sized value from mmap-like calls is not an error, however it looks signed.
        assert_eq!(result(-4096), Ok(-4096));
        assert_eq!(result(isize::MIN), Ok(isize::MIN));
    }
}
