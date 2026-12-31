//! Fake root and permission bits. Root ignores them; the app that plays root (`-0`) is only the
//! files' owner. A bootc image's directories under `/usr` are 0555, so without this rpm could not
//! unpack a package. As proot does, the owner's missing bits are added for the length of the one call
//! that needs them and put back after it.
//!
//! The file is held by a descriptor, so what is put back goes to the same file even if the call
//! moved or removed its name. A process killed in between leaves the owner's bits on. Two calls at
//! once are safe: the one that finds the bits already there neither adds nor removes them (it may
//! still lose them to the other before its own call, and fail as if this were not here).

use crate::calls::state;
use crate::nr;
use crate::sys::*;

const S_IFMT: u32 = 0o170000;
const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;

/// The owner's bits, added to one file until this is dropped.
pub struct Lift {
    fd: isize,
    mode: u32,
}

/// `chmod` of the file an `O_PATH` descriptor is of, which `fchmod` refuses.
fn chmod(fd: isize, mode: u32) -> isize {
    let mut path = *b"/proc/self/fd/\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";
    let mut digits = [0u8; 20];
    let d = utoa(fd as usize, &mut digits);
    path[14..14 + d.len()].copy_from_slice(d);
    // SAFETY: a NUL-terminated string.
    unsafe {
        raw(
            nr::FCHMODAT,
            [
                AT_FDCWD as usize,
                path.as_ptr() as usize,
                mode as usize,
                0,
                0,
                0,
            ],
        )
    }
}

impl Drop for Lift {
    fn drop(&mut self) {
        chmod(self.fd, self.mode);
        // SAFETY: the descriptor `itself` opened.
        unsafe { raw(nr::CLOSE, [self.fd as usize, 0, 0, 0, 0, 0]) };
    }
}

/// Whether the guest is root and the app is not.
pub fn plays_root() -> bool {
    let st = state();
    st.fake.is_some_and(|f| f[0] == 0)
}

/// Gives the owner of the file or directory at `host` (NUL-terminated) the use of it. `None` when
/// there is nothing to add, or it can't be.
pub fn itself(host: &[u8]) -> Option<Lift> {
    if !plays_root() {
        return None;
    }
    let mut stx = [0u8; 256];
    // SAFETY: a NUL-terminated string, then the descriptor just opened and a buffer of statx's size.
    unsafe {
        let fd = raw(
            nr::OPENAT,
            [
                AT_FDCWD as usize,
                host.as_ptr() as usize,
                O_PATH | O_NOFOLLOW | O_CLOEXEC,
                0,
                0,
                0,
            ],
        );
        if fd < 0 {
            return None;
        }
        let r = raw(
            nr::STATX,
            [
                fd as usize,
                c"".as_ptr() as usize,
                AT_EMPTY_PATH,
                3, // STATX_TYPE | STATX_MODE
                stx.as_mut_ptr() as usize,
                0,
            ],
        );
        let mode = u32::from(u16::from_ne_bytes([stx[28], stx[29]]));
        let need = match mode & S_IFMT {
            S_IFDIR => 0o700,
            S_IFREG => 0o600,
            _ => 0,
        };
        let mode = mode & 0o7777;
        if r == 0 && mode & need != need && chmod(fd, mode | need) == 0 {
            return Some(Lift { fd, mode });
        }
        raw(nr::CLOSE, [fd as usize, 0, 0, 0, 0, 0]);
    }
    None
}

/// As [`itself`], for the directory the name at `host` is in.
pub fn parent(host: &mut [u8]) -> Option<Lift> {
    if !plays_root() {
        return None;
    }
    let len = host.iter().position(|&c| c == 0)?;
    let slash = host[..len].iter().rposition(|&c| c == b'/')?;
    if slash == 0 {
        return None; // the host's own root
    }
    host[slash] = 0;
    let lift = itself(host);
    host[slash] = b'/';
    lift
}
