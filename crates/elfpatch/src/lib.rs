//! Makes a copy of a guest's loader or libc cheaper to run under the direct launcher.
//!
//! glibc makes a few system calls at every program and thread start that Android's app seccomp
//! filter traps: `set_robust_list`, `rseq`, and on Android 14 `clone3`. glibc carries on when they
//! fail with `ENOSYS`, and the direct launcher's SIGSYS handler gives it that answer, at the price
//! of a signal each time. Here the call sites themselves are rewritten to produce `-ENOSYS` without
//! entering the kernel:
//!
//! ```text
//! arm64:   mov x8, #nr ... svc #0   ->  the svc becomes  mov x0, #-38
//! x86-64:  mov eax, nr ; syscall    ->  mov rax, -38
//! ```
//!
//! Only sites that load the call number as an immediate just before the call are touched; a number
//! that arrives in a register (`syscall(3)`) is left to the launcher. The file's size and layout do
//! not change. The deployment is never written: droidc keeps the patched copies beside it and the
//! launcher binds them over the originals (`crates/droidc/src/direct.rs`).

const ENOSYS: i32 = 38;
const EM_X86_64: u16 = 62;
const EM_AARCH64: u16 = 183;

struct Call {
    name: &'static str,
    arm64: u32,
    x86_64: u32,
}

const CALLS: [Call; 3] = [
    Call {
        name: "set_robust_list",
        arm64: 99,
        x86_64: 273,
    },
    Call {
        name: "rseq",
        arm64: 293,
        x86_64: 334,
    },
    Call {
        name: "clone3",
        arm64: 435,
        x86_64: 435,
    },
];

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// Not a 64-bit little-endian ELF file, or its program headers lie outside it.
    NotElf,
    /// An ELF file for a machine other than arm64 and x86-64.
    Machine(u16),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::NotElf => write!(f, "not a 64-bit ELF file"),
            Error::Machine(m) => write!(f, "ELF machine {m} is neither arm64 nor x86-64"),
        }
    }
}

impl std::error::Error for Error {}

/// How many sites of each call were rewritten, in the order `set_robust_list`, `rseq`, `clone3`.
#[derive(Debug, Default, PartialEq, Eq, Clone, Copy)]
pub struct Report {
    pub sites: [usize; 3],
}

impl Report {
    pub fn total(&self) -> usize {
        self.sites.iter().sum()
    }

    pub fn names() -> [&'static str; 3] {
        CALLS.map(|c| c.name)
    }
}

fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn u64le(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().expect("eight bytes"))
}

/// File ranges of the executable `PT_LOAD` segments.
fn exec_ranges(b: &[u8]) -> Result<Vec<(usize, usize)>, Error> {
    if b.len() < 64 || b[..4] != *b"\x7fELF" || b[4] != 2 || b[5] != 1 {
        return Err(Error::NotElf);
    }
    let (phoff, phentsize, phnum) = (
        u64le(b, 32) as usize,
        usize::from(u16le(b, 54)),
        usize::from(u16le(b, 56)),
    );
    let end = phnum
        .checked_mul(phentsize)
        .and_then(|n| n.checked_add(phoff))
        .ok_or(Error::NotElf)?;
    if phentsize < 56 || end > b.len() {
        return Err(Error::NotElf);
    }
    let mut out = Vec::new();
    for p in (0..phnum).map(|i| phoff + i * phentsize) {
        let (kind, flags) = (u32le(b, p), u32le(b, p + 4));
        let (off, filesz) = (u64le(b, p + 8) as usize, u64le(b, p + 32) as usize);
        if kind == 1 && flags & 1 != 0 {
            let hi = off
                .checked_add(filesz)
                .filter(|&hi| hi <= b.len())
                .ok_or(Error::NotElf)?;
            out.push((off, hi));
        }
    }
    Ok(out)
}

fn patch_arm64(b: &mut [u8], ranges: &[(usize, usize)], nr: u32) -> usize {
    const SVC0: u32 = 0xd400_0001;
    let movz_x8 = 0xd280_0008 | (nr << 5); // mov x8, #nr
    let mov_w8 = 0x5280_0008 | (nr << 5); // mov w8, #nr
    let mov_x0_enosys = 0x9280_0000 | ((ENOSYS as u32 - 1) << 5); // movn x0, #37, which is mov x0, #-38
    let mut n = 0;
    for &(lo, hi) in ranges {
        let mut o = (lo + 3) & !3;
        while o + 4 <= hi {
            let load = u32le(b, o);
            if load == movz_x8 || load == mov_w8 {
                // The first svc within 16 instructions, unless x8 is written again before it.
                let mut q = o + 4;
                for _ in 0..16 {
                    if q + 4 > hi {
                        break;
                    }
                    let w = u32le(b, q);
                    if w == SVC0 {
                        b[q..q + 4].copy_from_slice(&mov_x0_enosys.to_le_bytes());
                        n += 1;
                        break;
                    }
                    // Anything that could change x8 or leave this straight line: a write to register
                    // 8, or a branch. Reading the instruction class would allow more; this allows
                    // what glibc's inline calls look like and nothing doubtful.
                    let branch = w & 0x7c00_0000 == 0x1400_0000 // b, bl
                        || w & 0x7e00_0000 == 0x3400_0000 // cbz, cbnz
                        || w & 0x7e00_0000 == 0x3600_0000 // tbz, tbnz
                        || w & 0xff00_0010 == 0x5400_0000 // b.cond
                        || w & 0xfe00_0000 == 0xd600_0000; // br, blr, ret
                    if w & 0x1f == 8 || branch {
                        break;
                    }
                    q += 4;
                }
            }
            o += 4;
        }
    }
    n
}

fn patch_x86_64(b: &mut [u8], ranges: &[(usize, usize)], nr: u32) -> usize {
    let mut pattern = [0xb8, 0, 0, 0, 0, 0x0f, 0x05]; // mov eax, nr ; syscall
    pattern[1..5].copy_from_slice(&nr.to_le_bytes());
    // mov rax, -38, sign-extended: seven bytes too. `mov eax, -38` would leave a positive 64-bit
    // value, which callers that test rax take for success.
    let mut replacement = [0x48, 0xc7, 0xc0, 0, 0, 0, 0];
    replacement[3..].copy_from_slice(&(-ENOSYS).to_le_bytes());
    let mut n = 0;
    for &(lo, hi) in ranges {
        let mut o = lo;
        while o + 7 <= hi {
            if b[o..o + 7] == pattern {
                b[o..o + 7].copy_from_slice(&replacement);
                n += 1;
                o += 7;
            } else {
                o += 1;
            }
        }
    }
    n
}

/// Rewrites the call sites in `elf`, the whole contents of a loader or libc, in place.
pub fn patch(elf: &mut [u8]) -> Result<Report, Error> {
    let ranges = exec_ranges(elf)?;
    let machine = u16le(elf, 18);
    let mut report = Report::default();
    for (i, call) in CALLS.iter().enumerate() {
        report.sites[i] = match machine {
            EM_AARCH64 => patch_arm64(elf, &ranges, call.arm64),
            EM_X86_64 => patch_x86_64(elf, &ranges, call.x86_64),
            other => return Err(Error::Machine(other)),
        };
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file with one executable segment holding `text`, and one data segment holding the same
    /// bytes, which must be left alone.
    fn elf(machine: u16, text: &[u8]) -> Vec<u8> {
        let mut b = vec![0u8; 64 + 2 * 56];
        b[..6].copy_from_slice(b"\x7fELF\x02\x01");
        b[18..20].copy_from_slice(&machine.to_le_bytes());
        b[32..40].copy_from_slice(&64u64.to_le_bytes());
        b[54..56].copy_from_slice(&56u16.to_le_bytes());
        b[56..58].copy_from_slice(&2u16.to_le_bytes());
        for (i, flags) in [5u32, 6].into_iter().enumerate() {
            let p = 64 + i * 56;
            let off = 176 + i * text.len();
            b[p..p + 4].copy_from_slice(&1u32.to_le_bytes());
            b[p + 4..p + 8].copy_from_slice(&flags.to_le_bytes());
            b[p + 8..p + 16].copy_from_slice(&(off as u64).to_le_bytes());
            b[p + 32..p + 40].copy_from_slice(&(text.len() as u64).to_le_bytes());
        }
        b.extend_from_slice(text);
        b.extend_from_slice(text);
        b
    }

    fn words(w: &[u32]) -> Vec<u8> {
        w.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    const NOP: u32 = 0xd503_201f;
    const SVC: u32 = 0xd400_0001;
    const ENOSYS_X0: u32 = 0x9280_04a0;

    #[test]
    fn arm64_sites_are_rewritten_where_the_number_is_loaded_just_before() {
        let text = words(&[
            0xd280_0c68,
            NOP,
            SVC, // mov x8, #99 (set_robust_list); svc
            0x5280_24a8,
            SVC, // mov w8, #293 (rseq); svc
            0xd280_3668,
            SVC, // mov x8, #435 (clone3); svc
            0xd280_0808,
            SVC, // mov x8, #64 (write): not one of ours
        ]);
        let mut b = elf(EM_AARCH64, &text);
        assert_eq!(patch(&mut b).unwrap(), Report { sites: [1, 1, 1] });
        let got: Vec<u32> = b[176..176 + text.len()]
            .chunks(4)
            .map(|c| u32le(c, 0))
            .collect();
        assert_eq!(
            got,
            [
                0xd280_0c68,
                NOP,
                ENOSYS_X0,
                0x5280_24a8,
                ENOSYS_X0,
                0xd280_3668,
                ENOSYS_X0,
                0xd280_0808,
                SVC
            ]
        );
        assert_eq!(
            b[176 + text.len()..],
            text[..],
            "the data segment is not code"
        );
    }

    #[test]
    fn arm64_sites_that_are_not_a_straight_line_are_left() {
        for between in [
            0xd280_0028, // mov x8, #1: the number changes
            0xaa01_03e8, // mov x8, x1
            0x1400_0002, // b: the svc may belong to another path
            0xb400_0040, // cbz x0
            0x5400_0040, // b.eq
            0xd65f_03c0, // ret
        ] {
            let mut b = elf(EM_AARCH64, &words(&[0xd280_0c68, between, SVC]));
            assert_eq!(patch(&mut b).unwrap().total(), 0, "{between:#x}");
        }
        // Too far: more than 16 instructions.
        let mut far = vec![0xd280_0c68];
        far.extend([NOP; 17]);
        far.push(SVC);
        assert_eq!(
            patch(&mut elf(EM_AARCH64, &words(&far))).unwrap().total(),
            0
        );
    }

    #[test]
    fn x86_64_sites_return_the_whole_register() {
        let mut text = vec![0x90];
        text.extend([0xb8, 0x11, 0x01, 0, 0, 0x0f, 0x05]); // mov eax, 273; syscall
        text.extend([0xb8, 0x4e, 0x01, 0, 0, 0x0f, 0x05]); // mov eax, 334; syscall
        text.extend([0xb8, 0x01, 0, 0, 0, 0x0f, 0x05]); // mov eax, 1; syscall
        text.extend([0xb8, 0xb3, 0x01, 0, 0, 0x90, 0x0f, 0x05]); // mov eax, 435; nop; syscall
        let mut b = elf(EM_X86_64, &text);
        assert_eq!(patch(&mut b).unwrap(), Report { sites: [1, 1, 0] });
        let enosys = [0x48, 0xc7, 0xc0, 0xda, 0xff, 0xff, 0xff]; // mov rax, -38
        assert_eq!(b[177..184], enosys);
        assert_eq!(b[184..191], enosys);
        assert_eq!(
            b[191..176 + text.len()],
            text[15..],
            "other calls are untouched"
        );
        assert_eq!(b.len(), 176 + 2 * text.len(), "the size does not change");
    }

    #[test]
    fn other_files_are_refused() {
        assert_eq!(patch(&mut b"#!/bin/sh\n".to_vec()), Err(Error::NotElf));
        assert_eq!(patch(&mut elf(40, &[0; 8])), Err(Error::Machine(40)));
        let mut cut = elf(EM_X86_64, &[0; 8]);
        cut.truncate(180);
        assert_eq!(
            patch(&mut cut),
            Err(Error::NotElf),
            "a segment past the end of the file"
        );
        let mut big_endian = elf(EM_X86_64, &[0; 8]);
        big_endian[5] = 2;
        assert_eq!(patch(&mut big_endian), Err(Error::NotElf));
    }

    #[test]
    fn this_machines_libc_has_the_sites() {
        // The real thing: glibc makes set_robust_list and rseq inline in the loader or libc.
        let found = [
            "/lib/x86_64-linux-gnu",
            "/lib/aarch64-linux-gnu",
            "/lib64",
            "/usr/lib64",
            "/usr/lib",
        ]
        .iter()
        .flat_map(|d| {
            [
                format!("{d}/libc.so.6"),
                format!("{d}/ld-linux-x86-64.so.2"),
                format!("{d}/ld-linux-aarch64.so.1"),
            ]
        })
        .filter_map(|p| std::fs::read(p).ok())
        .filter_map(|mut b| patch(&mut b).ok())
        .map(|r| r.total())
        .sum::<usize>();
        if std::path::Path::new("/etc/alpine-release").exists() {
            return; // musl makes neither call this way
        }
        assert!(
            found >= 2,
            "expected set_robust_list and rseq sites in this machine's glibc, found {found}"
        );
    }
}
