//! Startup: read the command line, map the guest program, hand over.
//!
//! The command line is the subset of proot's that Selkie and droidc's spawn server already write:
//!
//! ```text
//! droidc-launch [-r ROOTFS] [-b HOST[:GUEST][!]]... [-w CWD] [-0 | -i UID:GID]
//!               [--link2symlink] [--hook GUEST-PATH] [--trace] [--argv0 NAME] [--] PROGRAM [ARG]...
//! ```
//!
//! `--kill-on-exit` and `--sysvipc` are accepted and do nothing.

use crate::calls::state;
use crate::filter;
use crate::handler;
use crate::load::{self, Image};
use crate::nr;
use crate::path::{resolve, Bind, Last, Slot, MAX_BINDS};
use crate::sys::*;

/// The auxiliary vector entry that carries [`handler::entry`] to the hook ("droi").
pub const AT_DROIDC_ENTRY: usize = 0x6472_6f69;

const AT_NULL: usize = 0;
const AT_PHDR: usize = 3;
const AT_PHENT: usize = 4;
const AT_PHNUM: usize = 5;
const AT_PAGESZ: usize = 6;
const AT_BASE: usize = 7;
const AT_ENTRY: usize = 9;
const AT_EXECFN: usize = 31;

fn die(parts: &[&[u8]]) -> ! {
    eprint(&[b"droidc-launch: "]);
    eprint(parts);
    eprint(&[b"\n"]);
    exit(127)
}

fn exit(code: usize) -> ! {
    loop {
        // SAFETY: exit_group does not return.
        unsafe { raw(nr::EXIT_GROUP, [code, 0, 0, 0, 0, 0]) };
    }
}

/// Memory that lives as long as the process: strings the guest's `execve` calls will need again.
struct Arena {
    next: usize,
    end: usize,
}

impl Arena {
    fn new(size: usize) -> Arena {
        // SAFETY: an anonymous private mapping.
        let p = unsafe { raw(nr::MMAP, [0, size, 3, 0x22, usize::MAX, 0]) };
        if p < 0 {
            die(&[b"out of memory"]);
        }
        Arena {
            next: p as usize,
            end: p as usize + size,
        }
    }

    fn alloc(&mut self, len: usize) -> &'static mut [u8] {
        if self.next + len + 1 > self.end {
            die(&[b"command line too long"]);
        }
        // SAFETY: fresh, zeroed, never reused or unmapped.
        let s = unsafe { core::slice::from_raw_parts_mut(self.next as *mut u8, len) };
        self.next += len + 1; // the byte after stays zero: every string here is NUL-terminated
        s
    }

    fn save(&mut self, parts: &[&[u8]]) -> &'static [u8] {
        let out = self.alloc(parts.iter().map(|p| p.len()).sum());
        let mut at = 0;
        for p in parts {
            out[at..at + p.len()].copy_from_slice(p);
            at += p.len();
        }
        out
    }
}

fn strip_slashes(mut p: &[u8]) -> &[u8] {
    while let [rest @ .., b'/'] = p {
        p = rest;
    }
    p
}

/// The host path the kernel knows `path` by, with every symlink followed: what `getcwd` and
/// `/proc/self/fd` will say of places under it, which is how a relative path finds its way back
/// into the guest. Android's app directory is itself reached through one (`/data/user/0`), and so
/// is droidc's `current`. A path that cannot be opened, or procfs's own, is kept as given.
fn real(arena: &mut Arena, path: &'static [u8]) -> &'static [u8] {
    if path.is_empty() || path == b"/proc" || path.starts_with(b"/proc/") {
        return path;
    }
    // SAFETY: `path` is NUL-terminated in the arena.
    let fd = unsafe {
        raw(
            nr::OPENAT,
            [
                AT_FDCWD as usize,
                path.as_ptr() as usize,
                O_PATH | O_CLOEXEC,
                0,
                0,
                0,
            ],
        )
    };
    if fd < 0 {
        return path;
    }
    let mut name = *b"/proc/self/fd/\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";
    let mut digits = [0u8; 20];
    let d = utoa(fd as usize, &mut digits);
    name[14..14 + d.len()].copy_from_slice(d);
    let Ok(mut sc) = Slot::take() else {
        die(&[b"out of memory"])
    };
    // SAFETY: a NUL-terminated name and a buffer of the length given; then the descriptor is closed.
    let n = unsafe {
        let n = raw(
            nr::READLINKAT,
            [
                AT_FDCWD as usize,
                name.as_ptr() as usize,
                sc.host.as_mut_ptr() as usize,
                sc.host.len(),
                0,
                0,
            ],
        );
        raw(nr::CLOSE, [fd as usize, 0, 0, 0, 0, 0]);
        n
    };
    if n <= 0 || n as usize >= sc.host.len() || sc.host[0] != b'/' {
        return path;
    }
    arena.save(&[strip_slashes(&sc.host[..n as usize])])
}

fn parse_u32(s: &[u8]) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    s.iter().try_fold(0u32, |n, &c| {
        if c.is_ascii_digit() {
            n.checked_mul(10)?.checked_add(u32::from(c - b'0'))
        } else {
            None
        }
    })
}

/// `HOST[:GUEST][!]`. The guest side is made canonical through the binds before it, as proot does:
/// `/home/user` is found under `/var/home` when `/home` is a link there. `!` keeps a final link.
fn add_bind(arena: &mut Arena, spec: &[u8]) {
    let st = state();
    let (host, guest) = match spec.iter().position(|&c| c == b':') {
        Some(i) => (&spec[..i], &spec[i + 1..]),
        None => (spec, spec),
    };
    let (guest, last) = match guest {
        [rest @ .., b'!'] => (rest, Last::Entry),
        _ => (guest, Last::Follow),
    };
    let host = match host {
        [rest @ .., b'!'] if spec.len() == host.len() => rest,
        _ => host,
    };
    if host.first() != Some(&b'/') || guest.first() != Some(&b'/') {
        die(&[b"a bind needs absolute paths: ", spec]);
    }
    let host = arena.save(&[strip_slashes(host)]);
    let host = real(arena, host);
    // SAFETY: `host` is NUL-terminated in the arena (an empty one is `/`).
    let there = unsafe {
        raw(
            nr::FACCESSAT,
            [
                AT_FDCWD as usize,
                if host.is_empty() {
                    c"/".as_ptr() as usize
                } else {
                    host.as_ptr() as usize
                },
                0,
                0,
                0,
                0,
            ],
        )
    };
    if there < 0 {
        return; // proot skips a bind whose host side is missing, and so does this
    }
    let Ok(mut sc) = Slot::take() else {
        die(&[b"out of memory"])
    };
    let guest = match resolve(&st.cfg, &mut sc, AT_FDCWD, guest, last) {
        Ok(_) => arena.save(&[&sc.g[..sc.glen]]),
        Err(_) => arena.save(&[strip_slashes(guest)]),
    };
    if guest.is_empty() {
        // A bind over `/` hides the root, as under proot: a bubblewrap sandbox that shows its caller's
        // tree (`--bind / /`, Flatpak's install triggers) is started this way.
        st.cfg.root = host;
        return;
    }
    if st.cfg.nbinds == MAX_BINDS {
        die(&[b"too many binds"]);
    }
    st.cfg.binds[st.cfg.nbinds] = Bind { host, guest };
    st.cfg.nbinds += 1;
}

struct Args {
    /// Index of the program in `argv`; `argc` when there is none.
    program: usize,
    argv0: Option<&'static [u8]>,
    cwd: Option<&'static [u8]>,
    hook: Option<&'static [u8]>,
}

/// The options a guest's `execve` passes on, packed into the one argument of `--opts`: each as its
/// length in decimal, a colon, and its bytes. One argument, so that the SIGSYS handler has no list
/// to copy on a stack it does not own (see `calls::exec`).
struct Kept {
    buf: &'static mut [u8],
    len: usize,
}

impl Kept {
    fn push(&mut self, arg: &[u8]) {
        let mut digits = [0u8; 20];
        for part in [utoa(arg.len(), &mut digits), b":", arg] {
            self.buf[self.len..self.len + part.len()].copy_from_slice(part);
            self.len += part.len();
        }
    }
}

/// The next option packed in `blob`, and what follows it.
fn unpack(blob: &'static [u8]) -> Option<(&'static [u8], &'static [u8])> {
    let colon = blob.iter().position(|&c| c == b':')?;
    let len = parse_u32(&blob[..colon])? as usize;
    let rest = &blob[colon + 1..];
    (len <= rest.len()).then(|| rest.split_at(len))
}

unsafe fn parse(arena: &mut Arena, argc: usize, argv: *const *const u8) -> Args {
    let mut out = Args {
        program: argc,
        argv0: None,
        cwd: None,
        hook: None,
    };
    // Room for every argument packed, whether it came packed or not.
    let mut room = 1;
    for i in 0..argc {
        // SAFETY: the kernel's argument vector.
        room += unsafe { word(*argv.add(i)) }.len() + 21;
    }
    let mut kept = Kept {
        buf: arena.alloc(room),
        len: 0,
    };
    // SAFETY: as the caller's.
    out.program = unsafe { options(arena, &mut kept, &mut out, argc, argv, 1) }.min(argc);
    state().opts = kept.buf.as_ptr(); // the arena is zeroed: the string ends where it was filled to
    out
}

/// Reads options from `argv[first..]` and returns the index of the first word that is not one.
unsafe fn options(
    arena: &mut Arena,
    kept: &mut Kept,
    out: &mut Args,
    argc: usize,
    argv: *const *const u8,
    first: usize,
) -> usize {
    let st = state();
    // SAFETY: the kernel's argument vector, or one made here from `--opts`.
    let arg = |i: usize| unsafe { word(*argv.add(i)) };
    let mut i = first;
    while i < argc {
        let a = arg(i);
        let mut keep = true;
        let mut value = |i: &mut usize| -> &'static [u8] {
            *i += 1;
            if *i >= argc {
                die(&[a, b" needs a value"]);
            }
            arena.save(&[arg(*i)])
        };
        let first = i;
        match a {
            b"--" => {
                i += 1;
                break;
            }
            b"-r" => {
                let given = value(&mut i);
                let root = arena.save(&[strip_slashes(given)]);
                st.cfg.root = real(arena, root);
            }
            b"-b" => {
                let spec = value(&mut i);
                add_bind(arena, spec);
            }
            b"-w" => {
                out.cwd = Some(value(&mut i));
                keep = false;
            }
            b"-i" => {
                let v = value(&mut i);
                let mut parts = v.splitn(2, |&c| c == b':');
                match (
                    parts.next().and_then(parse_u32),
                    parts.next().and_then(parse_u32),
                ) {
                    (Some(uid), Some(gid)) => st.fake = Some([uid, gid]),
                    _ => die(&[b"-i needs UID:GID, not ", v]),
                }
            }
            b"-0" => st.fake = Some([0, 0]),
            b"--hook" => out.hook = Some(value(&mut i)),
            b"--argv0" => {
                out.argv0 = Some(value(&mut i));
                keep = false;
            }
            b"--opts" => {
                // What a guest's execve passes: the options this launcher's parent kept.
                let mut blob = value(&mut i);
                keep = false;
                let count = blob.iter().filter(|&&c| c == b':').count();
                let list = arena.alloc((count + 1) * 8 + 8);
                // The arena packs bytes; a pointer array wants its alignment.
                let list = list
                    .as_mut_ptr()
                    .wrapping_add(list.as_ptr().align_offset(8))
                    as *mut *const u8;
                let mut n = 0;
                while !blob.is_empty() {
                    let Some((one, rest)) = unpack(blob) else {
                        die(&[b"--opts is not a packed option list"])
                    };
                    // SAFETY: `count` bounds the number of options in the blob.
                    unsafe { list.add(n).write(arena.save(&[one]).as_ptr()) };
                    n += 1;
                    blob = rest;
                }
                // SAFETY: `n` NUL-terminated strings in the arena.
                if unsafe { options(arena, kept, out, n, list, 0) } != n {
                    die(&[b"--opts holds something that is not an option"]);
                }
            }
            b"--link2symlink" => {
                if st.cfg.l2s_prefix.is_empty() {
                    st.cfg.l2s_prefix = b".l2s.";
                }
            }
            // Which of proot's two names new chains get: `.l2s.` (Termux's, and the default) or
            // `.proot.l2s.`. Both are read either way.
            b"--l2s-prefix" => {
                let v = value(&mut i);
                if v != b".l2s." && v != b".proot.l2s." {
                    die(&[b"--l2s-prefix is .l2s. or .proot.l2s., not ", v]);
                }
                st.cfg.l2s_prefix = v;
            }
            // As given, not by its real path: proot resolves a chain's targets as guest paths, so
            // Selkie binds this directory at its own path, and the targets must say that path.
            b"--l2s-dir" => st.cfg.l2s_dir = value(&mut i),
            b"--trace" => st.trace = true,
            b"--kill-on-exit" | b"--sysvipc" => {}
            _ if a.first() == Some(&b'-') => die(&[b"unknown option ", a]),
            _ => break,
        }
        if keep {
            for j in first..=i {
                kept.push(arg(j));
            }
        }
        i += 1;
    }
    i
}

/// Finds `name` on the guest's `PATH`, as a shell would for the first command.
unsafe fn search_path(arena: &mut Arena, envp: *const *const u8, name: &[u8]) -> &'static [u8] {
    let mut path: &[u8] = b"/usr/local/bin:/usr/bin:/bin";
    let mut i = 0;
    // SAFETY: the kernel's environment vector.
    unsafe {
        while !(*envp.add(i)).is_null() {
            if let Some(v) = word(*envp.add(i)).strip_prefix(b"PATH=") {
                path = v;
            }
            i += 1;
        }
    }
    let Ok(mut sc) = Slot::take() else {
        die(&[b"out of memory"])
    };
    for dir in path
        .split(|&c| c == b':')
        .filter(|d| d.first() == Some(&b'/'))
    {
        let candidate = arena.save(&[dir, b"/", name]);
        if resolve(&state().cfg, &mut sc, AT_FDCWD, candidate, Last::Follow).is_ok() {
            // SAFETY: the host path is NUL-terminated in the scratch buffer.
            if unsafe {
                raw(
                    nr::FACCESSAT,
                    [AT_FDCWD as usize, sc.host.as_ptr() as usize, 1, 0, 0, 0],
                )
            } == 0
            {
                return candidate;
            }
        }
    }
    die(&[name, b": not found"]);
}

/// Opens a guest path for reading. Returns the descriptor and leaves the canonical guest path in the
/// slot.
fn open_guest(sc: &mut Slot, path: &[u8]) -> isize {
    match resolve(&state().cfg, sc, AT_FDCWD, path, Last::Follow) {
        // SAFETY: the host path is NUL-terminated in the scratch buffer.
        Ok(r) => unsafe {
            raw(
                nr::OPENAT,
                [
                    r.dirfd as usize,
                    sc.host.as_ptr() as usize,
                    O_CLOEXEC,
                    0,
                    0,
                    0,
                ],
            )
        },
        Err(e) => e,
    }
}

fn errno_text(e: isize) -> &'static [u8] {
    match -e {
        ENOENT => b"no such file or directory",
        EACCES => b"permission denied",
        ENOEXEC => b"not a program for this machine",
        EINVAL => b"its segments are aligned to less than this kernel's page size",
        ENOMEM => b"out of memory",
        _ => b"cannot be loaded",
    }
}

/// The launcher's entry point, called on its own small stack with the stack the kernel built.
///
/// # Safety
/// `sp` must be the initial process stack; `image` the launcher's own address range.
pub unsafe fn start(sp: *mut usize, image: (usize, usize)) -> ! {
    // SAFETY: throughout, `sp` is the kernel's argc / argv / envp / auxv block.
    unsafe {
        let argc = *sp;
        let argv = sp.add(1) as *const *const u8;
        let envp = argv.add(argc + 1);
        let mut nenv = 0;
        while !(*envp.add(nenv)).is_null() {
            nenv += 1;
        }
        let auxv = envp.add(nenv + 1) as *mut [usize; 2];
        let (mut naux, mut page) = (0, 4096);
        while (*auxv.add(naux))[0] != AT_NULL {
            if (*auxv.add(naux))[0] == AT_PAGESZ {
                page = (*auxv.add(naux))[1];
            }
            naux += 1;
        }

        let mut arena = Arena::new(1 << 20);
        let st = state();
        st.real = [
            raw(nr::GETUID, [0; 6]) as u32,
            raw(nr::GETGID, [0; 6]) as u32,
        ];
        let me = arena.alloc(PATH_MAX);
        let n = raw(
            nr::READLINKAT,
            [
                AT_FDCWD as usize,
                c"/proc/self/exe".as_ptr() as usize,
                me.as_mut_ptr() as usize,
                PATH_MAX - 1,
                0,
                0,
            ],
        );
        st.self_path = if n > 0 { me.as_ptr() } else { *argv };

        let args = parse(&mut arena, argc, argv);
        if let Some(cwd) = args.cwd {
            let Ok(mut sc) = Slot::take() else {
                die(&[b"out of memory"])
            };
            let ok = resolve(&st.cfg, &mut sc, AT_FDCWD, cwd, Last::Follow).is_ok()
                && raw(nr::CHDIR, [sc.host.as_ptr() as usize, 0, 0, 0, 0, 0]) == 0;
            if !ok && resolve(&st.cfg, &mut sc, AT_FDCWD, b"/", Last::Follow).is_ok() {
                raw(nr::CHDIR, [sc.host.as_ptr() as usize, 0, 0, 0, 0, 0]);
            }
        }

        // The guest's argument vector: `head` strings the launcher holds, then the kernel's own from
        // `tail` on.
        let mut head: [&'static [u8]; 4] = [b""; 4];
        let mut nhead = 1;
        let tail = (args.program + 1).min(argc);
        let mut program: &'static [u8] = if args.program < argc {
            arena.save(&[word(*argv.add(args.program))])
        } else {
            arena.save(&[b"/bin/sh"])
        };
        if !program.contains(&b'/') {
            program = search_path(&mut arena, envp, program);
        }
        head[0] = args.argv0.unwrap_or(program);

        let Ok(mut sc) = Slot::take() else {
            die(&[b"out of memory"])
        };
        let mut fd;
        let mut depth = 0;
        loop {
            fd = open_guest(&mut sc, program);
            if fd < 0 {
                die(&[program, b": ", errno_text(fd)]);
            }
            let mut line = [0u8; 256];
            let n = raw(
                nr::PREAD64,
                [fd as usize, line.as_mut_ptr() as usize, line.len(), 0, 0, 0],
            )
            .max(0) as usize;
            if n < 2 || line[..2] != *b"#!" {
                break;
            }
            // A script: run its interpreter with the script as an argument, as the kernel does.
            raw(nr::CLOSE, [fd as usize, 0, 0, 0, 0, 0]);
            depth += 1;
            if depth > 4 {
                die(&[program, b": too many levels of interpreters"]);
            }
            let text = &line[2..n];
            let text = &text[..text.iter().position(|&c| c == b'\n').unwrap_or(text.len())];
            let trim = |s: &'static [u8]| -> &'static [u8] {
                let s = &s[s
                    .iter()
                    .position(|&c| c != b' ' && c != b'\t')
                    .unwrap_or(s.len())..];
                &s[..s
                    .iter()
                    .rposition(|&c| c != b' ' && c != b'\t' && c != b'\r')
                    .map_or(0, |i| i + 1)]
            };
            let text = trim(arena.save(&[text]));
            let split = text
                .iter()
                .position(|&c| c == b' ' || c == b'\t')
                .unwrap_or(text.len());
            let interpreter = arena.save(&[&text[..split]]);
            let argument = arena.save(&[trim(&text[split..])]);
            if interpreter.is_empty() {
                die(&[program, b": bad interpreter line"]);
            }
            // [argv0, …] becomes [interpreter, argument?, script, …]. A nested script keeps only the
            // innermost pair, which is all the kernel keeps too.
            head[0] = interpreter;
            nhead = 1;
            if !argument.is_empty() {
                head[nhead] = argument;
                nhead += 1;
            }
            head[nhead] = program;
            nhead += 1;
            program = interpreter;
        }
        st.cfg.exe = arena.save(&[&sc.g[..sc.glen]]);

        let main = match load::map(fd as usize, page) {
            Ok(image) => image,
            Err(e) => die(&[program, b": ", errno_text(e.errno())]),
        };
        raw(nr::CLOSE, [fd as usize, 0, 0, 0, 0, 0]);
        let mut loader: Option<Image> = None;
        if main.interp_len > 0 {
            let name = &main.interp[..main.interp_len];
            let fd = open_guest(&mut sc, name);
            if fd < 0 {
                die(&[program, b": its loader ", name, b": ", errno_text(fd)]);
            }
            match load::map(fd as usize, page) {
                Ok(image) => loader = Some(image),
                Err(e) => die(&[name, b": ", errno_text(e.errno())]),
            }
            raw(nr::CLOSE, [fd as usize, 0, 0, 0, 0, 0]);
        }
        // A tree without the hook at that path gets none: a sandbox whose root is another tree (a
        // Flatpak runtime, through droidc's bubblewrap stand-in) keeps the launcher's options, and
        // the loader would complain in every program about a preload it cannot open.
        let hook = args.hook.filter(|hook| {
            let fd = open_guest(&mut sc, hook);
            fd >= 0 && raw(nr::CLOSE, [fd as usize, 0, 0, 0, 0, 0]) == 0
        });
        drop(sc);

        // The hook is a glibc library: preload it for glibc programs and keep it away from others.
        let mut preload: Option<&'static [u8]> = None;
        let mut preload_at = nenv;
        if let Some(hook) = hook {
            let name = main.interp[..main.interp_len]
                .rsplit(|&c| c == b'/')
                .next()
                .unwrap_or(b"");
            let glibc = name.starts_with(b"ld-linux") || name.starts_with(b"ld64.so");
            let mut old: &[u8] = b"";
            for i in 0..nenv {
                if let Some(v) = word(*envp.add(i)).strip_prefix(b"LD_PRELOAD=") {
                    (old, preload_at) = (v, i);
                }
            }
            let mut value = arena.save(&[b"LD_PRELOAD=", if glibc { hook } else { b"" }]);
            for entry in old
                .split(|&c| c == b':' || c == b' ')
                .filter(|e| !e.is_empty() && *e != hook)
            {
                value = arena.save(&[value, if value.len() > 11 { b":" } else { b"" }, entry]);
            }
            preload = Some(value);
        }

        if handler::install(image) < 0 {
            die(&[b"cannot take SIGSYS"]);
        }
        if raw(nr::CLOSE, [filter::PROBE_FD as usize, 0, 0, 0, 0, 0])
            != -(filter::PROBE_ERRNO as isize)
        {
            // Not inherited from a launcher further up: this is the first.
            let mut insns = [filter::Insn {
                code: 0,
                jt: 0,
                jf: 0,
                k: 0,
            }; filter::MAX_INSNS];
            let len = filter::build(
                &mut insns,
                image.0 as u64,
                (image.1 - image.0) as u32,
                st.fake.is_some(),
            );
            let prog = [len, insns.as_ptr() as usize];
            const PR_SET_SECCOMP: usize = 22;
            const PR_SET_NO_NEW_PRIVS: usize = 38;
            raw(nr::PRCTL, [PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0, 0]);
            let r = raw(
                nr::PRCTL,
                [PR_SET_SECCOMP, 2, prog.as_ptr() as usize, 0, 0, 0],
            );
            if r < 0 {
                die(&[b"cannot install the system call filter"]);
            }
        }

        // What /proc/<pid>/cmdline and `ps` show: the guest's command line in place of the
        // launcher's, when it fits where the launcher's was.
        let area_start = *argv as *mut u8;
        let last = *argv.add(argc - 1);
        let area_end = last.add(strnlen(last, usize::MAX) + 1) as *mut u8;
        let tail_start = if tail < argc {
            *argv.add(tail) as *mut u8
        } else {
            area_end
        };
        let tail_len = area_end as usize - tail_start as usize;
        let head_len: usize = head[..nhead].iter().map(|h| h.len() + 1).sum();
        let mut shift = 0;
        if argc > 0 && head_len + tail_len <= area_end as usize - area_start as usize {
            let mut at = area_start;
            let mut moved: [&'static [u8]; 4] = [b""; 4];
            // The strings in `head` may lie in the area about to be overwritten only if they came
            // from the arena: they did, all of them.
            let dest = area_start.add(head_len);
            core::ptr::copy(tail_start, dest, tail_len);
            for (i, h) in head[..nhead].iter().enumerate() {
                core::ptr::copy_nonoverlapping(h.as_ptr(), at, h.len());
                *at.add(h.len()) = 0;
                moved[i] = core::slice::from_raw_parts(at, h.len());
                at = at.add(h.len() + 1);
            }
            core::ptr::write_bytes(
                dest.add(tail_len),
                0,
                area_end as usize - dest as usize - tail_len,
            );
            head = moved;
            shift = tail_start as usize - dest as usize;
        }
        let name = program.rsplit(|&c| c == b'/').next().unwrap_or(program);
        const PR_SET_NAME: usize = 15;
        raw(
            nr::PRCTL,
            [
                PR_SET_NAME,
                arena.save(&[&name[..name.len().min(15)]]).as_ptr() as usize,
                0,
                0,
                0,
                0,
            ],
        );

        // The new stack block, below the kernel's: argc, argv, envp, auxv.
        let ntail = argc - tail;
        let add_env = usize::from(preload.is_some_and(|p| p.len() > 11) && preload_at == nenv);
        let words = 1 + nhead + ntail + 1 + nenv + add_env + 1 + 2 * (naux + 2);
        let new_sp = ((sp as usize - words * 8) & !15) as *mut usize;
        let mut w = new_sp;
        let mut put = |v: usize| {
            w.write(v);
            w = w.add(1);
        };
        put(nhead + ntail);
        for h in &head[..nhead] {
            put(h.as_ptr() as usize);
        }
        for i in tail..argc {
            put(*argv.add(i) as usize - shift);
        }
        put(0);
        for i in 0..nenv {
            match preload {
                Some(p) if i == preload_at => {
                    if p.len() > 11 {
                        put(p.as_ptr() as usize);
                    }
                }
                _ => put(*envp.add(i) as usize),
            }
        }
        if add_env == 1 {
            put(preload.unwrap_or(b"").as_ptr() as usize);
        }
        put(0);
        for i in 0..naux {
            let [key, value] = *auxv.add(i);
            put(key);
            put(match key {
                AT_PHDR => main.phdr,
                AT_PHENT => 56,
                AT_PHNUM => main.phnum,
                AT_BASE => loader.as_ref().map_or(0, |l| l.bias),
                AT_ENTRY => main.entry,
                AT_EXECFN => program.as_ptr() as usize,
                _ => value,
            });
        }
        put(AT_DROIDC_ENTRY);
        put(handler::entry as *const () as usize);
        put(AT_NULL);
        put(0);

        jump(
            new_sp as usize,
            loader.as_ref().map_or(main.entry, |l| l.entry),
        )
    }
}

/// Starts the guest: the stack pointer at the block `start` built, registers as after `execve`.
unsafe fn jump(sp: usize, entry: usize) -> ! {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: control leaves the launcher for good.
    unsafe {
        core::arch::asm!("mov rsp, {sp}", "xor edx, edx", "xor ebp, ebp", "jmp {entry}", sp = in(reg) sp, entry = in(reg) entry, options(noreturn))
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: control leaves the launcher for good.
    unsafe {
        core::arch::asm!("mov sp, {sp}", "mov x0, xzr", "mov x29, xzr", "mov x30, xzr", "br {entry}", sp = in(reg) sp, entry = in(reg) entry, options(noreturn))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::ffi::CString;
    use std::fs;
    use std::vec::Vec;

    fn text(s: &[u8]) -> &str {
        core::str::from_utf8(s).unwrap()
    }

    #[test]
    fn small_parsers() {
        assert_eq!(strip_slashes(b"/a/b//"), b"/a/b");
        assert_eq!(strip_slashes(b"/"), b"");
        assert_eq!(parse_u32(b"1000"), Some(1000));
        assert_eq!(parse_u32(b"4294967295"), Some(u32::MAX));
        assert_eq!(parse_u32(b"4294967296"), None);
        assert_eq!(parse_u32(b""), None);
        assert_eq!(parse_u32(b"10x"), None);
        assert_eq!(text(errno_text(-ENOENT)), "no such file or directory");
        assert_eq!(text(errno_text(-EACCES)), "permission denied");
        assert_eq!(text(errno_text(-ENOEXEC)), "not a program for this machine");
        assert!(text(errno_text(-EINVAL)).contains("page size"));
        assert_eq!(text(errno_text(-ENOMEM)), "out of memory");
        assert_eq!(text(errno_text(-5)), "cannot be loaded");
    }

    /// One test: the options land in the launcher's one state.
    #[test]
    fn the_command_line_is_proots() {
        let dir =
            std::env::temp_dir().join(std::format!("droidc-launch-start-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("rootfs/usr/bin")).unwrap();
        fs::create_dir_all(dir.join("rootfs/var/home")).unwrap();
        fs::create_dir_all(dir.join("shared")).unwrap();
        std::os::unix::fs::symlink("var/home", dir.join("rootfs/home")).unwrap();
        std::os::unix::fs::symlink("usr/bin", dir.join("rootfs/bin")).unwrap();
        fs::write(dir.join("rootfs/usr/bin/tool"), "").unwrap();
        fs::write(dir.join("rootfs/usr/bin/data"), "").unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            dir.join("rootfs/usr/bin/tool"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        fs::set_permissions(
            dir.join("rootfs/usr/bin/data"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let dir = fs::canonicalize(&dir).unwrap();
        let d = dir.to_str().unwrap();

        let words: Vec<CString> = [
            "droidc-launch",
            "--kill-on-exit",
            "--link2symlink",
            "--sysvipc",
            "-i",
            "1000:1001",
            "-r",
            &std::format!("{d}/rootfs/"),
            "-w",
            "/root",
            "-b",
            &std::format!("{d}/shared:/home/user"),
            "-b",
            &std::format!("{d}/shared:/mnt/x/"),
            "-b",
            &std::format!("{d}/absent:/mnt/absent"),
            "-b",
            "/proc",
            "--l2s-dir",
            &std::format!("{d}/shared"),
            "--hook",
            "/usr/lib/droidc/guesthook.so",
            "--argv0",
            "-sh",
            "--trace",
            "tool",
            "-r",
            "an argument of the program's",
        ]
        .iter()
        .map(|w| CString::new(*w).unwrap())
        .collect();
        let argv: Vec<*const u8> = words.iter().map(|w| w.as_ptr().cast()).collect();
        let mut arena = Arena::new(1 << 20);
        let st = state();
        // SAFETY: a NUL-terminated argument vector of `argv.len()` strings.
        let args = unsafe { parse(&mut arena, argv.len(), argv.as_ptr()) };

        assert_eq!(args.program, 25, "the first word that is not an option");
        assert_eq!(args.cwd.map(text), Some("/root"));
        assert_eq!(args.argv0.map(text), Some("-sh"));
        assert_eq!(args.hook.map(text), Some("/usr/lib/droidc/guesthook.so"));
        assert_eq!(text(st.cfg.root), std::format!("{d}/rootfs"));
        assert_eq!(st.fake, Some([1000, 1001]));
        assert_eq!(st.cfg.l2s_prefix, b".l2s.");
        assert_eq!(text(st.cfg.l2s_dir), std::format!("{d}/shared"));
        assert!(st.trace);
        // The guest side is canonical in the guest (/home is a link to /var/home); a bind whose
        // host side is missing is skipped; a bare path binds to itself.
        let binds: Vec<(&str, &str)> = st.cfg.binds[..st.cfg.nbinds]
            .iter()
            .map(|b| (text(b.host), text(b.guest)))
            .collect();
        let shared = std::format!("{d}/shared");
        assert_eq!(
            binds,
            [
                (shared.as_str(), "/var/home/user"),
                (shared.as_str(), "/mnt/x"),
                ("/proc", "/proc")
            ]
        );
        // What a guest's execve passes on, packed into one argument: every option but the working
        // directory and argv[0], which belong to the first program only.
        // SAFETY: a NUL-terminated string in the arena.
        let packed: &'static [u8] = unsafe { word(st.opts) };
        let mut kept: Vec<&str> = Vec::new();
        let mut rest = packed;
        while !rest.is_empty() {
            let (one, more) = unpack(rest).unwrap();
            kept.push(text(one));
            rest = more;
        }
        assert_eq!(kept.len(), 20);
        assert_eq!(
            kept[..5],
            [
                "--kill-on-exit",
                "--link2symlink",
                "--sysvipc",
                "-i",
                "1000:1001"
            ]
        );
        assert!(!kept.contains(&"-w") && !kept.contains(&"--argv0") && !kept.contains(&"-sh"));
        assert_eq!(
            kept[kept.len() - 3..],
            ["--hook", "/usr/lib/droidc/guesthook.so", "--trace"]
        );
        assert!(packed.starts_with(b"14:--kill-on-exit14:--link2symlink9:--sysvipc2:-i9:1000:1001"));

        // A launcher started by a guest's execve reads the same options back from `--opts`, and
        // keeps them for the programs it starts in turn.
        let before: Vec<(std::string::String, std::string::String)> = binds
            .iter()
            .map(|(h, g)| (std::string::String::from(*h), std::string::String::from(*g)))
            .collect();
        st.cfg = crate::path::Cfg::empty();
        st.fake = None;
        st.trace = false;
        let words: Vec<CString> = [
            b"droidc-launch".as_slice(),
            b"--opts",
            packed,
            b"--argv0",
            b"sh",
            b"--",
            b"/bin/sh",
            b"-c",
            b"true",
        ]
        .iter()
        .map(|w| CString::new(*w).unwrap())
        .collect();
        let argv: Vec<*const u8> = words.iter().map(|w| w.as_ptr().cast()).collect();
        // SAFETY: as above.
        let again = unsafe { parse(&mut arena, argv.len(), argv.as_ptr()) };
        assert_eq!(again.program, 6);
        assert_eq!(again.argv0.map(text), Some("sh"));
        assert_eq!(again.cwd, None);
        assert_eq!(again.hook.map(text), Some("/usr/lib/droidc/guesthook.so"));
        assert_eq!(text(st.cfg.root), std::format!("{d}/rootfs"));
        assert_eq!(st.fake, Some([1000, 1001]));
        assert!(st.trace);
        let after: Vec<(std::string::String, std::string::String)> = st.cfg.binds[..st.cfg.nbinds]
            .iter()
            .map(|b| (text(b.host).into(), text(b.guest).into()))
            .collect();
        assert_eq!(after, before);
        // SAFETY: a NUL-terminated string in the arena.
        assert_eq!(unsafe { word(st.opts) }, packed);

        assert_eq!(unpack(b"3:ab"), None);
        assert_eq!(unpack(b"x:ab"), None);
        assert_eq!(unpack(b"2ab"), None);
        assert_eq!(
            unpack(b"0:rest"),
            Some((b"".as_slice(), b"rest".as_slice()))
        );

        // The first program is found on the guest's PATH, by the guest's links, if it can be run.
        let env: Vec<CString> = ["HOME=/root", "PATH=relative:/nowhere:/bin:/usr/bin"]
            .iter()
            .map(|w| CString::new(*w).unwrap())
            .collect();
        let mut envp: Vec<*const u8> = env.iter().map(|w| w.as_ptr().cast()).collect();
        envp.push(core::ptr::null());
        // SAFETY: a NULL-terminated environment vector.
        assert_eq!(
            text(unsafe { search_path(&mut arena, envp.as_ptr(), b"tool") }),
            "/bin/tool"
        );
        let none = [core::ptr::null::<u8>()];
        // SAFETY: an empty environment: the default PATH.
        assert_eq!(
            text(unsafe { search_path(&mut arena, none.as_ptr(), b"tool") }),
            "/usr/bin/tool"
        );

        // Opening a guest path leaves its canonical guest name behind.
        let mut sc = Slot::take().unwrap();
        let fd = open_guest(&mut sc, b"/bin/data");
        assert!(fd >= 0);
        assert_eq!(text(&sc.g[..sc.glen]), "/usr/bin/data");
        // SAFETY: the descriptor just opened.
        unsafe { raw(nr::CLOSE, [fd as usize, 0, 0, 0, 0, 0]) };
        assert_eq!(open_guest(&mut sc, b"/bin/absent"), -ENOENT);
        drop(sc);

        // `--` ends the options, and `-0` is root.
        let words: Vec<CString> = ["droidc-launch", "-0", "--", "-not-an-option"]
            .iter()
            .map(|w| CString::new(*w).unwrap())
            .collect();
        let argv: Vec<*const u8> = words.iter().map(|w| w.as_ptr().cast()).collect();
        // SAFETY: as above.
        let args = unsafe { parse(&mut arena, argv.len(), argv.as_ptr()) };
        assert_eq!(args.program, 3);
        assert_eq!(st.fake, Some([0, 0]));

        // Selkie binds some eighty paths, so the packed options run to many times a path's length
        // in one argument. A launcher that took that for an empty string would start the program
        // with no root and no binds: in the host's tree.
        st.cfg = crate::path::Cfg::empty();
        let many = 60;
        let mut long: Vec<CString> = std::vec![
            CString::new("droidc-launch").unwrap(),
            CString::new("-r").unwrap(),
            CString::new(std::format!("{d}/rootfs")).unwrap(),
        ];
        for i in 0..many {
            long.push(CString::new("-b").unwrap());
            long.push(
                CString::new(std::format!("{d}/shared:/mnt/{}/{i}", "n".repeat(120))).unwrap(),
            );
        }
        long.push(CString::new("/bin/sh").unwrap());
        let argv: Vec<*const u8> = long.iter().map(|w| w.as_ptr().cast()).collect();
        // SAFETY: as above.
        let first = unsafe { parse(&mut arena, argv.len(), argv.as_ptr()) };
        assert_eq!(first.program, argv.len() - 1);
        assert_eq!(st.cfg.nbinds, many);
        // SAFETY: a NUL-terminated string in the arena.
        let packed: &'static [u8] = unsafe { word(st.opts) };
        assert!(packed.len() > 2 * PATH_MAX, "{} bytes", packed.len());
        st.cfg = crate::path::Cfg::empty();
        let words: Vec<CString> = [
            b"droidc-launch".as_slice(),
            b"--opts",
            packed,
            b"--",
            b"/bin/sh",
        ]
        .iter()
        .map(|w| CString::new(*w).unwrap())
        .collect();
        let argv: Vec<*const u8> = words.iter().map(|w| w.as_ptr().cast()).collect();
        // SAFETY: as above.
        let again = unsafe { parse(&mut arena, argv.len(), argv.as_ptr()) };
        assert_eq!(again.program, 4);
        assert_eq!(text(st.cfg.root), std::format!("{d}/rootfs"));
        assert_eq!(st.cfg.nbinds, many);
        assert_eq!(
            text(st.cfg.binds[many - 1].guest),
            std::format!("/mnt/{}/{}", "n".repeat(120), many - 1)
        );
        // SAFETY: as above.
        assert_eq!(unsafe { word(st.opts) }, packed);

        // Leave the state as the other tests of this crate expect it.
        st.cfg = crate::path::Cfg::empty();
        st.fake = None;
        st.trace = false;
        st.opts = core::ptr::null();
        fs::remove_dir_all(dir).unwrap();
    }
}
