//! The launcher's seccomp filter.
//!
//! It traps the calls [`crate::calls::dispatch`] answers, unless the call comes from the launcher's
//! own image: that is how the handler makes the real call. Filters survive `execve`, and every guest
//! `execve` runs the launcher again at the same fixed address, so one filter serves a whole process
//! tree. A launcher asks whether it is already there with [`PROBE_FD`].
//!
//! Android's own app filter is still in force; the kernel takes the stricter answer of the two.

use crate::nr;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(C)]
pub struct Insn {
    pub code: u16,
    pub jt: u8,
    pub jf: u8,
    pub k: u32,
}

pub const MAX_INSNS: usize = 400;

const LD: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
const JEQ: u16 = 0x15;
const JGE: u16 = 0x35;
const RET: u16 = 0x06;
const ALLOW: u32 = 0x7fff_0000;
const TRAP: u32 = 0x0003_0000;
const ERRNO: u32 = 0x0005_0000;

// struct seccomp_data { int nr; u32 arch; u64 instruction_pointer; u64 args[6]; }, little-endian.
const NR: u32 = 0;
const ARCH: u32 = 4;
const IP_LO: u32 = 8;
const IP_HI: u32 = 12;
const fn arg_lo(i: u32) -> u32 {
    16 + 8 * i
}

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xc000_003e;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xc000_00b7;

/// `close(PROBE_FD)` fails with [`PROBE_ERRNO`] once the filter is installed, and with `EBADF` before.
pub const PROBE_FD: u32 = 0x7fd5_01dc;
pub const PROBE_ERRNO: u32 = 77;

/// Calls that take a path. Those the dispatcher only refuses are here too: let through, they would
/// name the host's files.
const PATHS: &[usize] = &[
    nr::SETXATTR,
    nr::LSETXATTR,
    nr::GETXATTR,
    nr::LGETXATTR,
    nr::LISTXATTR,
    nr::LLISTXATTR,
    nr::REMOVEXATTR,
    nr::LREMOVEXATTR,
    nr::GETCWD,
    nr::INOTIFY_ADD_WATCH,
    nr::MKNODAT,
    nr::MKDIRAT,
    nr::UNLINKAT,
    nr::SYMLINKAT,
    nr::LINKAT,
    nr::RENAMEAT,
    nr::STATFS,
    nr::TRUNCATE,
    nr::FACCESSAT,
    nr::CHDIR,
    nr::CHROOT,
    nr::FCHMODAT,
    nr::FCHOWNAT,
    nr::OPENAT,
    nr::READLINKAT,
    nr::NEWFSTATAT,
    nr::UTIMENSAT,
    nr::BIND,
    nr::CONNECT,
    nr::EXECVE,
    nr::RENAMEAT2,
    nr::EXECVEAT,
    nr::STATX,
    nr::OPENAT2,
    nr::OPEN_TREE,
    nr::MOVE_MOUNT,
    nr::FSPICK,
    nr::MOUNT_SETATTR,
    nr::OPEN_TREE_ATTR,
    nr::SETXATTRAT,
    nr::GETXATTRAT,
    nr::LISTXATTRAT,
    nr::REMOVEXATTRAT,
    nr::FACCESSAT2,
    nr::FCHMODAT2,
    // The guest's SIGSYS action is kept by the launcher, and no action may block SIGSYS.
    nr::RT_SIGACTION,
    // clone3 can start a child with every handler reset (CLONE_CLEAR_SIGHAND, which glibc's
    // posix_spawn asks for), the launcher's included. Answered with ENOSYS, libc falls back to clone
    // and resets the handlers one by one, through rt_sigaction above.
    nr::CLONE3,
];

#[cfg(target_arch = "x86_64")]
const OLD_PATHS: &[usize] = &[
    nr::OPEN,
    nr::STAT,
    nr::LSTAT,
    nr::ACCESS,
    nr::RENAME,
    nr::MKDIR,
    nr::RMDIR,
    nr::CREAT,
    nr::LINK,
    nr::UNLINK,
    nr::SYMLINK,
    nr::READLINK,
    nr::CHMOD,
    nr::CHOWN,
    nr::LCHOWN,
    nr::UTIME,
    nr::MKNOD,
    nr::UTIMES,
    nr::FUTIMESAT,
];
#[cfg(target_arch = "aarch64")]
const OLD_PATHS: &[usize] = &[];

/// Calls that report or change who the process is, and `fstat`, whose answer names an owner.
const IDENTITY: &[usize] = &[
    nr::FSTAT,
    nr::FCHOWN,
    nr::GETUID,
    nr::GETEUID,
    nr::GETGID,
    nr::GETEGID,
    nr::GETRESUID,
    nr::GETRESGID,
    nr::GETGROUPS,
    nr::SETUID,
    nr::SETGID,
    nr::SETREUID,
    nr::SETREGID,
    nr::SETRESUID,
    nr::SETRESGID,
    nr::SETGROUPS,
    nr::SETFSUID,
    nr::SETFSGID,
];

struct Out<'a> {
    insns: &'a mut [Insn; MAX_INSNS],
    len: usize,
}

impl Out<'_> {
    fn push(&mut self, code: u16, jt: u8, jf: u8, k: u32) -> usize {
        self.insns[self.len] = Insn { code, jt, jf, k };
        self.len += 1;
        self.len - 1
    }

    /// A search tree over sorted call numbers; every leaf returns.
    fn tree(&mut self, sorted: &[u32]) {
        if sorted.len() <= 3 {
            for &n in sorted {
                self.push(JEQ, 0, 1, n);
                self.push(RET, 0, 0, TRAP);
            }
            self.push(RET, 0, 0, ALLOW);
            return;
        }
        let mid = sorted.len() / 2;
        let branch = self.push(JGE, 0, 0, sorted[mid]);
        self.tree(&sorted[..mid]);
        // One byte, of the lower half's length: the test builds every filter with this checked.
        let offset = self.len - branch - 1;
        debug_assert!(offset <= 0xff, "a branch over {offset} instructions");
        self.insns[branch].jt = offset as u8;
        self.tree(&sorted[mid..]);
    }
}

/// Writes the filter for a launcher image at `[base, base + size)` and returns its length. `identity`
/// adds the calls that only matter when the guest is shown another uid.
pub fn build(insns: &mut [Insn; MAX_INSNS], base: u64, size: u32, identity: bool) -> usize {
    let mut sorted = [0u32; 128];
    let mut count = 0;
    for &n in PATHS
        .iter()
        .chain(OLD_PATHS)
        .chain(if identity { IDENTITY } else { &[] })
    {
        let mut i = count;
        while i > 0 && sorted[i - 1] > n as u32 {
            sorted[i] = sorted[i - 1];
            i -= 1;
        }
        sorted[i] = n as u32;
        count += 1;
    }
    let (lo, hi) = (base as u32, (base >> 32) as u32);
    let mut o = Out { insns, len: 0 };
    // Another architecture's calls (a 32-bit program) are not the launcher's to answer.
    o.push(LD, 0, 0, ARCH);
    o.push(JEQ, 1, 0, AUDIT_ARCH);
    o.push(RET, 0, 0, ALLOW);
    // The probe, before anything else: the launcher is who asks.
    o.push(LD, 0, 0, NR);
    o.push(JEQ, 0, 4, nr::CLOSE as u32);
    o.push(LD, 0, 0, arg_lo(0));
    o.push(JEQ, 0, 1, PROBE_FD);
    o.push(RET, 0, 0, ERRNO | PROBE_ERRNO);
    o.push(RET, 0, 0, ALLOW);
    // The launcher's own calls.
    o.push(LD, 0, 0, IP_HI);
    o.push(JEQ, 0, 4, hi);
    o.push(LD, 0, 0, IP_LO);
    o.push(JGE, 0, 2, lo);
    o.push(JGE, 1, 0, lo.wrapping_add(size));
    o.push(RET, 0, 0, ALLOW);
    o.push(LD, 0, 0, NR);
    // sendto names a Unix socket file only when it carries an address; send() does not.
    // rt_sigprocmask only matters when it sets a mask.
    for (call, arg) in [(nr::SENDTO, 4), (nr::RT_SIGPROCMASK, 1)] {
        o.push(JEQ, 0, 6, call as u32);
        o.push(LD, 0, 0, arg_lo(arg));
        o.push(JEQ, 0, 3, 0);
        o.push(LD, 0, 0, arg_lo(arg) + 4);
        o.push(JEQ, 0, 1, 0);
        o.push(RET, 0, 0, ALLOW);
        o.push(RET, 0, 0, TRAP);
    }
    o.tree(&sorted[..count]);
    o.len
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::prelude::rust_2021::*;

    const BASE: u64 = 0x10_0000_0000;
    const SIZE: u32 = 0x100_0000;

    /// Runs the filter as the kernel would.
    fn run(prog: &[Insn], nr: usize, ip: u64, args: [u64; 6]) -> u32 {
        let mut data = Vec::new();
        data.extend((nr as u32).to_le_bytes());
        data.extend(AUDIT_ARCH.to_le_bytes());
        data.extend(ip.to_le_bytes());
        for a in args {
            data.extend(a.to_le_bytes());
        }
        let (mut a, mut pc) = (0u32, 0usize);
        loop {
            let i = prog[pc];
            pc += 1;
            match i.code {
                LD => {
                    a = u32::from_le_bytes(data[i.k as usize..i.k as usize + 4].try_into().unwrap())
                }
                JEQ => pc += if a == i.k { i.jt } else { i.jf } as usize,
                JGE => pc += if a >= i.k { i.jt } else { i.jf } as usize,
                RET => return i.k,
                other => unreachable!("instruction {other:#x}"),
            }
        }
    }

    fn filter(identity: bool) -> Vec<Insn> {
        let mut insns = [Insn {
            code: 0,
            jt: 0,
            jf: 0,
            k: 0,
        }; MAX_INSNS];
        let n = build(&mut insns, BASE, SIZE, identity);
        insns[..n].to_vec()
    }

    #[test]
    fn exactly_the_listed_calls_are_trapped() {
        for identity in [false, true] {
            let prog = filter(identity);
            assert!(prog.len() <= MAX_INSNS, "{} instructions", prog.len());
            for n in 0..600usize {
                let listed = PATHS.contains(&n)
                    || OLD_PATHS.contains(&n)
                    || (identity && IDENTITY.contains(&n));
                let special = n == nr::SENDTO || n == nr::RT_SIGPROCMASK;
                let expect = if listed || special { TRAP } else { ALLOW };
                assert_eq!(
                    run(&prog, n, 0x7000_0000_1234, [1; 6]),
                    expect,
                    "call {n}, identity {identity}"
                );
            }
        }
    }

    #[test]
    fn the_launchers_own_calls_pass() {
        let prog = filter(true);
        for ip in [BASE, BASE + 0x1234, BASE + u64::from(SIZE) - 1] {
            assert_eq!(run(&prog, nr::OPENAT, ip, [0; 6]), ALLOW, "{ip:#x}");
        }
        for ip in [BASE - 1, BASE + u64::from(SIZE), 0x1234, BASE + (1 << 32)] {
            assert_eq!(run(&prog, nr::OPENAT, ip, [0; 6]), TRAP, "{ip:#x}");
        }
    }

    #[test]
    fn calls_that_name_no_file_pass() {
        let prog = filter(true);
        let ip = 0x7000_0000_0000;
        assert_eq!(
            run(&prog, nr::SENDTO, ip, [3, 1, 1, 0, 0, 0]),
            ALLOW,
            "send()"
        );
        assert_eq!(
            run(&prog, nr::SENDTO, ip, [3, 1, 1, 0, 0x7fff_0000, 16]),
            TRAP
        );
        assert_eq!(
            run(&prog, nr::SENDTO, ip, [3, 1, 1, 0, 1 << 40, 16]),
            TRAP,
            "a high address"
        );
        assert_eq!(
            run(&prog, nr::RT_SIGPROCMASK, ip, [0, 0, 0x1000, 8, 0, 0]),
            ALLOW,
            "reading the mask"
        );
        assert_eq!(
            run(&prog, nr::RT_SIGPROCMASK, ip, [0, 0x1000, 0, 8, 0, 0]),
            TRAP
        );
    }

    #[test]
    fn the_probe_answers_only_for_its_descriptor() {
        let prog = filter(false);
        let ip = 0x7000_0000_0000;
        assert_eq!(
            run(&prog, nr::CLOSE, ip, [u64::from(PROBE_FD), 0, 0, 0, 0, 0]),
            ERRNO | PROBE_ERRNO
        );
        assert_eq!(run(&prog, nr::CLOSE, ip, [3, 0, 0, 0, 0, 0]), ALLOW);
        // From the launcher too: that is who asks.
        assert_eq!(
            run(
                &prog,
                nr::CLOSE,
                BASE + 8,
                [u64::from(PROBE_FD), 0, 0, 0, 0, 0]
            ),
            ERRNO | PROBE_ERRNO
        );
    }
}
