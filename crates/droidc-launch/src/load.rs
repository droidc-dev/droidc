//! Maps an ELF file the way the kernel's `execve` would.
//!
//! Android refuses `execve` on files in app storage, but it lets an app map them executable. So the
//! launcher maps the guest program and its loader itself and jumps to the loader.

use crate::nr;
use crate::sys::{raw, EINVAL, ENOEXEC, ENOMEM};

const PT_LOAD: u32 = 1;
const PT_INTERP: u32 = 3;
const PT_PHDR: u32 = 6;
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
#[cfg(target_arch = "x86_64")]
const MACHINE: u16 = 62;
#[cfg(target_arch = "aarch64")]
const MACHINE: u16 = 183;

const PROT_NONE: usize = 0;
const MAP_PRIVATE: usize = 0x02;
const MAP_FIXED: usize = 0x10;
const MAP_ANONYMOUS: usize = 0x20;
const MAP_FIXED_NOREPLACE: usize = 0x10_0000;

#[repr(C)]
#[derive(Clone, Copy)]
struct Ehdr {
    ident: [u8; 16],
    kind: u16,
    machine: u16,
    version: u32,
    entry: u64,
    phoff: u64,
    shoff: u64,
    flags: u32,
    ehsize: u16,
    phentsize: u16,
    phnum: u16,
    shentsize: u16,
    shnum: u16,
    shstrndx: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Phdr {
    kind: u32,
    flags: u32,
    offset: u64,
    vaddr: u64,
    paddr: u64,
    filesz: u64,
    memsz: u64,
    align: u64,
}

const MAX_PHDRS: usize = 64;
pub const INTERP_MAX: usize = 256;

/// A mapped ELF file.
pub struct Image {
    /// What to add to the file's addresses; the loader's `AT_BASE`.
    pub bias: usize,
    pub entry: usize,
    pub phdr: usize,
    pub phnum: usize,
    /// The loader the file asks for (`PT_INTERP`), without its NUL; empty for a static program.
    pub interp: [u8; INTERP_MAX],
    pub interp_len: usize,
}

/// Why a file could not be mapped.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// Not an ELF file for this machine.
    Format,
    /// Its segments are aligned to less than the kernel's page size: a 4 KB binary on a 16 KB kernel.
    Alignment,
    Sys(isize),
}

impl Error {
    pub fn errno(&self) -> isize {
        match self {
            Error::Format => -ENOEXEC,
            Error::Alignment => -EINVAL,
            Error::Sys(e) => *e,
        }
    }
}

unsafe fn pread(fd: usize, buf: *mut u8, len: usize, offset: u64) -> Result<(), Error> {
    let mut done = 0;
    while done < len {
        // SAFETY: the caller's buffer holds `len` bytes.
        let n = unsafe {
            raw(
                nr::PREAD64,
                [
                    fd,
                    buf.add(done) as usize,
                    len - done,
                    offset as usize + done,
                    0,
                    0,
                ],
            )
        };
        if n <= 0 {
            return Err(if n < 0 { Error::Sys(n) } else { Error::Format });
        }
        done += n as usize;
    }
    Ok(())
}

unsafe fn mmap(
    addr: usize,
    len: usize,
    prot: usize,
    flags: usize,
    fd: usize,
    offset: usize,
) -> Result<usize, Error> {
    // SAFETY: the caller maps over address space it reserved.
    let r = unsafe { raw(nr::MMAP, [addr, len, prot, flags, fd, offset]) };
    if r < 0 && r > -4096 {
        return Err(if r == -EINVAL && flags & MAP_ANONYMOUS == 0 {
            Error::Alignment
        } else {
            Error::Sys(r)
        });
    }
    Ok(r as usize)
}

/// Maps the file open on `fd`.
///
/// # Safety
/// `fd` must be an open file and `page` the kernel's page size. The mappings are new address space,
/// except for a non-relocatable program, which names its own addresses.
pub unsafe fn map(fd: usize, page: usize) -> Result<Image, Error> {
    // SAFETY: plain reads into local buffers, and maps as described above.
    unsafe {
        let mut eh = core::mem::zeroed::<Ehdr>();
        pread(fd, (&raw mut eh).cast(), core::mem::size_of::<Ehdr>(), 0)?;
        let phnum = usize::from(eh.phnum);
        if eh.ident[..4] != *b"\x7fELF"
            || eh.ident[4] != 2
            || eh.machine != MACHINE
            || (eh.kind != ET_EXEC && eh.kind != ET_DYN)
            || usize::from(eh.phentsize) != core::mem::size_of::<Phdr>()
            || phnum == 0
            || phnum > MAX_PHDRS
        {
            return Err(Error::Format);
        }
        let mut phdrs = [core::mem::zeroed::<Phdr>(); MAX_PHDRS];
        pread(
            fd,
            phdrs.as_mut_ptr().cast(),
            phnum * core::mem::size_of::<Phdr>(),
            eh.phoff,
        )?;
        let phdrs = &phdrs[..phnum];

        let mask = page - 1;
        let (mut lo, mut hi, mut align) = (usize::MAX, 0, page);
        for ph in phdrs.iter().filter(|p| p.kind == PT_LOAD) {
            lo = lo.min(ph.vaddr as usize & !mask);
            hi = hi.max((ph.vaddr as usize + ph.memsz as usize + mask) & !mask);
            if (ph.align as usize).is_power_of_two() {
                align = align.max(ph.align as usize);
            }
        }
        if lo >= hi {
            return Err(Error::Format);
        }
        let span = hi - lo;
        let bias = if eh.kind == ET_EXEC {
            let got = mmap(
                lo,
                span,
                PROT_NONE,
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE,
                usize::MAX,
                0,
            )?;
            if got != lo {
                raw(nr::MUNMAP, [got, span, 0, 0, 0, 0]);
                return Err(Error::Sys(-ENOMEM));
            }
            0
        } else {
            // Reserve the span at an address aligned as the file asks (64 KB on arm64, 2 MB for some
            // programs), then give back what is around it.
            let align = align.min(1 << 30);
            let got = mmap(
                0,
                span + align,
                PROT_NONE,
                MAP_PRIVATE | MAP_ANONYMOUS,
                usize::MAX,
                0,
            )?;
            let base = (got + align - 1) & !(align - 1);
            if base > got {
                raw(nr::MUNMAP, [got, base - got, 0, 0, 0, 0]);
            }
            let tail = got + span + align - (base + span);
            if tail > 0 {
                raw(nr::MUNMAP, [base + span, tail, 0, 0, 0, 0]);
            }
            base.wrapping_sub(lo)
        };

        let mut image = Image {
            bias,
            entry: bias.wrapping_add(eh.entry as usize),
            phdr: 0,
            phnum,
            interp: [0; INTERP_MAX],
            interp_len: 0,
        };
        for ph in phdrs {
            match ph.kind {
                PT_PHDR => image.phdr = bias.wrapping_add(ph.vaddr as usize),
                PT_INTERP => {
                    let len = ph.filesz as usize;
                    if len == 0 || len > INTERP_MAX {
                        return Err(Error::Format);
                    }
                    pread(fd, image.interp.as_mut_ptr(), len, ph.offset)?;
                    image.interp_len = image.interp[..len]
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(len);
                }
                PT_LOAD => {
                    let start = bias.wrapping_add(ph.vaddr as usize);
                    let page_start = start & !mask;
                    let lead = start - page_start;
                    let prot = (ph.flags as usize & 4) >> 2
                        | (ph.flags as usize & 2)
                        | (ph.flags as usize & 1) << 2;
                    if ph.offset as usize & mask != ph.vaddr as usize & mask {
                        return Err(Error::Alignment);
                    }
                    if ph.filesz > 0 {
                        mmap(
                            page_start,
                            ph.filesz as usize + lead,
                            prot,
                            MAP_PRIVATE | MAP_FIXED,
                            fd,
                            ph.offset as usize - lead,
                        )?;
                    }
                    if image.phdr == 0 && ph.offset <= eh.phoff && eh.phoff < ph.offset + ph.filesz
                    {
                        image.phdr = start + (eh.phoff - ph.offset) as usize;
                    }
                    if ph.memsz > ph.filesz {
                        // The file's last page holds whatever follows the segment in the file; the
                        // program expects zeroes there, and in the pages after it.
                        let file_end = start + ph.filesz as usize;
                        let zero_page = (file_end + mask) & !mask;
                        let end = start + ph.memsz as usize;
                        if prot & 2 != 0 && file_end < zero_page {
                            // To the end of the page, not of the segment: glibc's loader takes its
                            // first allocations from the rest of that page and expects zeroes.
                            core::ptr::write_bytes(file_end as *mut u8, 0, zero_page - file_end);
                        }
                        let bss_end = (end + mask) & !mask;
                        if bss_end > zero_page {
                            mmap(
                                zero_page,
                                bss_end - zero_page,
                                prot,
                                MAP_PRIVATE | MAP_FIXED | MAP_ANONYMOUS,
                                usize::MAX,
                                0,
                            )?;
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(image)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn the_test_binary_maps_and_asks_for_a_loader() {
        let me = std::fs::File::open("/proc/self/exe").unwrap();
        // SAFETY: a relocatable file mapped into fresh address space and never run.
        let image = unsafe { map(me.as_raw_fd() as usize, 4096) };
        // On a kernel with larger pages the test binary is still aligned for it; 4096 only makes the
        // mapping finer than it needs to be, which the kernel refuses there.
        let Ok(image) = image else {
            assert_eq!(image.err(), Some(Error::Alignment));
            return;
        };
        assert!(
            image.interp[..image.interp_len].starts_with(b"/lib"),
            "PT_INTERP"
        );
        assert!(image.entry > image.bias && image.phdr > image.bias);
        // SAFETY: the program headers were just mapped there.
        let first = unsafe { *(image.phdr as *const Phdr) };
        assert_eq!(first.kind, PT_PHDR);
    }

    #[test]
    fn a_file_that_is_not_a_program_is_refused() {
        let text = std::fs::File::open("/proc/self/cmdline").unwrap();
        // SAFETY: nothing is mapped for a file without an ELF header.
        let r = unsafe { map(text.as_raw_fd() as usize, 4096) };
        assert_eq!(r.err(), Some(Error::Format));
    }
}
