//! Hard links where the kernel refuses them: Android's policy denies `link(2)` to an app, and rpm,
//! Flatpak and git all need it. This makes them the way proot's link2symlink does, in the same
//! form on disk, so one container can be used by both launchers:
//!
//! ```text
//! a -> /host/dir/.l2s.a0001            the names, each a symlink to the intermediate
//! b -> /host/dir/.l2s.a0001
//! /host/dir/.l2s.a0001 -> /host/dir/.l2s.a0001.0002     the intermediate
//! /host/dir/.l2s.a0001.0002            the file, with its link count in its name
//! ```
//!
//! Reading such a chain is `path.rs`'s part: a name that leads into one is a regular file there.
//! Here are the three changes: a new link, and one fewer when a name is removed or replaced. All
//! paths are absolute host paths. Two processes changing one chain at once can leave its count
//! wrong, as under proot; nothing here takes a lock.

use crate::lift;
use crate::nr;
use crate::path::{Cfg, Scratch};
use crate::sys::*;

const S_IFMT: u32 = 0o170000;
const S_IFDIR: u32 = 0o040000;
const S_IFLNK: u32 = 0o120000;

/// The link count a data file carries in its name: `.l2s.name0001.0003` has three.
pub fn count(host: &[u8]) -> Option<u32> {
    let digits = host.rsplit(|&c| c == b'.').next()?;
    if digits.is_empty() || digits.len() > 9 {
        return None;
    }
    digits.iter().try_fold(0u32, |n, &c| {
        c.is_ascii_digit().then(|| n * 10 + u32::from(c - b'0'))
    })
}

/// Writes `n` in at least four digits, as proot does, and returns how many.
fn digits(n: u32, out: &mut [u8]) -> usize {
    let mut tmp = [0u8; 20];
    let text = utoa(n as usize, &mut tmp);
    let pad = 4usize.saturating_sub(text.len());
    out[..pad].fill(b'0');
    out[pad..pad + text.len()].copy_from_slice(text);
    pad + text.len()
}

fn readlink(path: *const u8, out: &mut [u8]) -> isize {
    // SAFETY: `path` is NUL-terminated; `out` is writable for its length, less the NUL added here.
    let n = unsafe {
        raw(
            nr::READLINKAT,
            [
                AT_FDCWD as usize,
                path as usize,
                out.as_mut_ptr() as usize,
                out.len() - 1,
                0,
                0,
            ],
        )
    };
    if n >= 0 {
        out[n as usize] = 0;
    }
    n
}

fn symlink(target: *const u8, at: *const u8) -> isize {
    // SAFETY: two NUL-terminated strings.
    unsafe {
        raw(
            nr::SYMLINKAT,
            [target as usize, AT_FDCWD as usize, at as usize, 0, 0, 0],
        )
    }
}

fn rename(from: *const u8, to: *const u8) -> isize {
    // SAFETY: two NUL-terminated strings.
    unsafe {
        raw(
            nr::RENAMEAT,
            [
                AT_FDCWD as usize,
                from as usize,
                AT_FDCWD as usize,
                to as usize,
                0,
                0,
            ],
        )
    }
}

fn unlink(path: *const u8) -> isize {
    // SAFETY: a NUL-terminated string.
    unsafe { raw(nr::UNLINKAT, [AT_FDCWD as usize, path as usize, 0, 0, 0, 0]) }
}

/// The file type bits of `path` itself, not of what it may link to.
fn kind(path: *const u8) -> Result<u32, isize> {
    let mut stx = [0u8; 256];
    // SAFETY: a NUL-terminated string and a buffer of statx's size.
    let r = unsafe {
        raw(
            nr::STATX,
            [
                AT_FDCWD as usize,
                path as usize,
                AT_SYMLINK_NOFOLLOW,
                1, // STATX_TYPE
                stx.as_mut_ptr() as usize,
                0,
            ],
        )
    };
    if r < 0 {
        return Err(r);
    }
    Ok(u32::from(u16::from_ne_bytes([stx[28], stx[29]])) & S_IFMT)
}

/// If the name in `sc.host` is one of a chain's, leaves the chain's intermediate in `sc.host2` and
/// returns its length. Call before the name is removed or replaced, and [`drop_one`] after.
pub fn chain_of(cfg: &Cfg, sc: &mut Scratch) -> Option<usize> {
    if cfg.l2s_prefix.is_empty() {
        return None;
    }
    let n = readlink(sc.host.as_ptr(), &mut sc.host2);
    (n > 0 && cfg.is_l2s(&sc.host2[..n as usize])).then_some(n as usize)
}

/// The chain whose intermediate is in `sc.host2[..n]` has one name fewer: the count in the data
/// file's name goes down, and with the last name the file goes too. Uses `sc.host` and `sc.g`.
pub fn drop_one(sc: &mut Scratch, n: usize) {
    let _dir = lift::parent(&mut sc.host2);
    let inter = sc.host2.as_ptr();
    let m = readlink(inter, &mut sc.host[..PATH_MAX]);
    if m <= 0 {
        return; // a broken chain: nothing to keep right
    }
    let m = m as usize;
    let Some(links) = count(&sc.host[..m]) else {
        return;
    };
    if links <= 1 {
        unlink(inter);
        unlink(sc.host.as_ptr());
        return;
    }
    let Some(len) = recount(&sc.host[..m], links - 1, &mut sc.g) else {
        return;
    };
    let _ = (n, len);
    if rename(sc.host.as_ptr(), sc.g.as_ptr()) == 0 {
        unlink(inter);
        symlink(sc.g.as_ptr(), inter);
    }
}

/// `data` with its count replaced by `links`, NUL-terminated in `out`; its length.
fn recount(data: &[u8], links: u32, out: &mut [u8; PATH_MAX]) -> Option<usize> {
    let stem = data.len() - data.iter().rev().position(|&c| c == b'.')?;
    if stem + 11 > out.len() {
        return None;
    }
    out[..stem].copy_from_slice(&data[..stem]);
    let len = stem + digits(links, &mut out[stem..]);
    out[len] = 0;
    Some(len)
}

/// `from.host` is one of procfs's links to an open file: puts the file's own name there, and says
/// whether it is a chain's data file (what [`link`] takes as `data`). A file whose name is gone
/// gets a name that does not exist, so linking it is `ENOENT`, as the kernel has it.
pub fn behind(cfg: &Cfg, from: &mut Scratch) -> Result<bool, isize> {
    let n = readlink(from.host.as_ptr(), &mut from.host2);
    if n < 0 {
        return Err(n);
    }
    let n = n as usize;
    if from.host2[0] != b'/' {
        return Err(-EXDEV); // a pipe or a socket, on a filesystem of its own
    }
    if n >= from.host.len() {
        return Err(-ENAMETOOLONG);
    }
    from.host[..=n].copy_from_slice(&from.host2[..=n]);
    Ok(cfg.is_l2s(&from.host[..n]))
}

/// `link(2)` from the name in `from.host` to the name in `to.host`. With `data`, `from.host` is
/// the data file of a chain that the guest's path led into (see `Resolved::l2s`), not a name.
pub fn link(cfg: &Cfg, from: &mut Scratch, data: bool, to: &mut Scratch) -> isize {
    match kind(to.host.as_ptr()) {
        Ok(_) => return -EEXIST,
        Err(e) if e != -ENOENT => return e,
        Err(_) => {}
    }
    // This is several changes, so a guest that is root gets its way before the first, not after one
    // was refused.
    let _dirs = (lift::parent(&mut to.host), lift::parent(&mut from.host));
    // Find the chain `from` is in: its intermediate into `from.host2`, its data file into
    // `to.host2`. Or make one of a file that has only its own name so far.
    let mut chained = data;
    if data {
        let len = from.host.iter().position(|&c| c == 0).unwrap_or(0);
        let Some(dot) = from.host[..len].iter().rposition(|&c| c == b'.') else {
            return -EIO;
        };
        to.host2[..=len].copy_from_slice(&from.host[..=len]);
        from.host2[..dot].copy_from_slice(&from.host[..dot]);
        from.host2[dot] = 0;
    } else {
        match kind(from.host.as_ptr()) {
            Err(e) => return e,
            Ok(S_IFDIR) => return -EPERM,
            Ok(S_IFLNK) => {
                let n = readlink(from.host.as_ptr(), &mut from.host2);
                if n > 0 && cfg.is_l2s(&from.host2[..n as usize]) {
                    if readlink(from.host2.as_ptr(), &mut to.host2[..PATH_MAX]) <= 0 {
                        return -ENOENT;
                    }
                    chained = true;
                } else if n > 0 {
                    // A second name for a symlink: another symlink that says the same. A chain
                    // would have to end in the link, which nothing that reads chains expects.
                    return symlink(from.host2.as_ptr(), to.host.as_ptr());
                } else {
                    return n;
                }
            }
            Ok(_) => {}
        }
    }
    let _chain = chained.then(|| lift::parent(&mut to.host2));
    if chained {
        let m = to.host2.iter().position(|&c| c == 0).unwrap_or(0);
        let Some(links) = count(&to.host2[..m]) else {
            return -EIO;
        };
        let Some(_) = recount(&to.host2[..m], links + 1, &mut from.g) else {
            return -ENAMETOOLONG;
        };
        let r = rename(to.host2.as_ptr(), from.g.as_ptr());
        if r < 0 {
            return r;
        }
        unlink(from.host2.as_ptr());
        let r = symlink(from.g.as_ptr(), from.host2.as_ptr());
        if r < 0 {
            return r;
        }
    } else {
        // <the chains' directory, or the file's own>/<prefix><name><NNNN>, the first that is free.
        let len = from.host.iter().position(|&c| c == 0).unwrap_or(0);
        let slash = from.host[..len]
            .iter()
            .rposition(|&c| c == b'/')
            .map_or(0, |i| i + 1);
        let dir: &[u8] = if cfg.l2s_dir.is_empty() {
            &from.host[..slash]
        } else {
            cfg.l2s_dir
        };
        let name = &from.host[slash..len];
        let needs_slash = usize::from(dir.last().is_some_and(|&c| c != b'/'));
        let stem = dir.len() + needs_slash + cfg.l2s_prefix.len() + name.len();
        if stem + 4 + 5 + 1 > PATH_MAX {
            return -ENAMETOOLONG;
        }
        let mut at = 0;
        for part in [dir, &b"/"[..needs_slash], cfg.l2s_prefix, name] {
            from.host2[at..at + part.len()].copy_from_slice(part);
            at += part.len();
        }
        let mut made = false;
        for suffix in 1..1000 {
            digits(suffix, &mut from.host2[stem..]);
            from.host2[stem + 4] = 0;
            to.host2[..stem + 4].copy_from_slice(&from.host2[..stem + 4]);
            to.host2[stem + 4..stem + 10].copy_from_slice(b".0002\0");
            // Taking the intermediate's name is what makes this chain's names its own.
            match symlink(to.host2.as_ptr(), from.host2.as_ptr()) {
                0 => {
                    made = true;
                    break;
                }
                e if e != -EEXIST => return e,
                _ => {}
            }
        }
        if !made {
            return -EMLINK;
        }
        let r = rename(from.host.as_ptr(), to.host2.as_ptr());
        if r < 0 {
            unlink(from.host2.as_ptr());
            return r;
        }
        let r = symlink(from.host2.as_ptr(), from.host.as_ptr());
        if r < 0 {
            rename(to.host2.as_ptr(), from.host.as_ptr());
            unlink(from.host2.as_ptr());
            return r;
        }
    }
    let r = symlink(from.host2.as_ptr(), to.host.as_ptr());
    if r < 0 {
        // The new name was not made after all: the chain is back to the names it had.
        let n = from.host2.iter().position(|&c| c == 0).unwrap_or(0);
        drop_one(from, n);
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_are_read_and_written_as_proot_does() {
        assert_eq!(count(b"/d/.l2s.name0001.0003"), Some(3));
        assert_eq!(count(b"/d/.l2s.name0001.12345"), Some(12345));
        assert_eq!(count(b"/d/.l2s.name0001."), None);
        assert_eq!(count(b"/d/.l2s.name0001.00x3"), None);
        assert_eq!(count(b"/d/.l2s.name0001.1234567890"), None);
        let mut out = [0u8; PATH_MAX];
        for (links, text) in [
            (1, &b"/d/.l2s.a.b0001.0001"[..]),
            (10, b"/d/.l2s.a.b0001.0010"),
            (9999, b"/d/.l2s.a.b0001.9999"),
            (10000, b"/d/.l2s.a.b0001.10000"),
        ] {
            let len = recount(b"/d/.l2s.a.b0001.0002", links, &mut out).unwrap();
            assert_eq!((&out[..len], out[len]), (text, 0));
            assert_eq!(count(text), Some(links));
        }
        assert_eq!(recount(b"no dot", 2, &mut out), None);
        let long = [b'a'; PATH_MAX];
        assert_eq!(recount(&long, 2, &mut out), None);
        let mut four = [b'x'; 12];
        assert_eq!(digits(7, &mut four), 4);
        assert_eq!(&four[..5], b"0007x");
        assert_eq!(digits(123_456, &mut four), 6);
        assert_eq!(&four[..6], b"123456");
    }
}
