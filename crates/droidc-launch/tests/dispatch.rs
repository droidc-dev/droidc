//! The dispatcher called in this process, the way the preloaded hook calls it: every answer the
//! launcher gives to a path or identity call, checked against a tree on disk.
//!
//! `tests/guest.rs` runs real programs through the launcher binary; this covers the same code where
//! a failure names the call. One test, because the launcher's state is one per process.

use droidc_launch::calls::{dispatch, state};
use droidc_launch::nr;
use droidc_launch::path::Bind;
use std::ffi::CString;
use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::Path;

const CWD: usize = libc::AT_FDCWD as usize;

fn leak(s: &str) -> &'static [u8] {
    Box::leak(s.to_string().into_boxed_str()).as_bytes()
}

fn c(s: &str) -> CString {
    CString::new(s).unwrap()
}

/// Asks the dispatcher; panics when it leaves the call to the kernel.
fn ask(n: usize, a: [usize; 6]) -> isize {
    // SAFETY: each caller passes that call's own arguments.
    unsafe { dispatch(n, a) }.unwrap_or_else(|| panic!("call {n} was not answered"))
}

fn open(path: &str, flags: i32) -> isize {
    let p = c(path);
    ask(
        nr::OPENAT,
        [CWD, p.as_ptr() as usize, flags as usize, 0o644, 0, 0],
    )
}

fn read_fd(fd: isize) -> String {
    assert!(fd >= 0, "open failed: {fd}");
    let mut buf = [0u8; 256];
    // SAFETY: a read into a local buffer, then closing the descriptor just opened.
    let n = unsafe {
        let n = libc::read(fd as i32, buf.as_mut_ptr().cast(), buf.len());
        libc::close(fd as i32);
        n
    };
    String::from_utf8_lossy(&buf[..n as usize]).into_owned()
}

fn stat(path: &str, flags: i32) -> Result<libc::stat, isize> {
    let p = c(path);
    // SAFETY: zeroed is a valid stat to be overwritten.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let a = [
        CWD,
        p.as_ptr() as usize,
        &mut st as *mut _ as usize,
        flags as usize,
        0,
        0,
    ];
    match ask(nr::NEWFSTATAT, a) {
        0 => Ok(st),
        e => Err(e),
    }
}

fn readlink(path: &str) -> Result<String, isize> {
    let p = c(path);
    let mut buf = [0u8; 256];
    let a = [
        CWD,
        p.as_ptr() as usize,
        buf.as_mut_ptr() as usize,
        buf.len(),
        0,
        0,
    ];
    match ask(nr::READLINKAT, a) {
        n if n >= 0 => Ok(String::from_utf8_lossy(&buf[..n as usize]).into_owned()),
        e => Err(e),
    }
}

fn getcwd() -> String {
    let mut buf = [0u8; 256];
    let n = ask(
        nr::GETCWD,
        [buf.as_mut_ptr() as usize, buf.len(), 0, 0, 0, 0],
    );
    assert!(n > 0, "getcwd: {n}");
    // The kernel's count includes the NUL.
    String::from_utf8_lossy(&buf[..n as usize - 1]).into_owned()
}

/// A call that takes one path first.
fn path1(n: usize, path: &str, rest: [usize; 2]) -> isize {
    let p = c(path);
    ask(n, [p.as_ptr() as usize, rest[0], rest[1], 0, 0, 0])
}

/// A call that takes a directory descriptor and a path first.
fn at1(n: usize, path: &str, rest: [usize; 3]) -> isize {
    let p = c(path);
    ask(n, [CWD, p.as_ptr() as usize, rest[0], rest[1], rest[2], 0])
}

fn two(n: usize, from: &str, to: &str, flags: usize) -> isize {
    let (f, t) = (c(from), c(to));
    ask(
        n,
        [CWD, f.as_ptr() as usize, CWD, t.as_ptr() as usize, flags, 0],
    )
}

fn tree(root: &Path, shared: &Path) {
    for dir in ["usr/bin", "usr/lib", "etc", "tmp", "home/user", "mnt"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    symlink("usr/bin", root.join("bin")).unwrap();
    fs::write(root.join("etc/os-release"), "NAME=guest\n").unwrap();
    // An absolute link is a guest path: it must not lead out of the tree.
    symlink("/etc/os-release", root.join("etc/release")).unwrap();
    symlink("../etc/os-release", root.join("usr/release")).unwrap();
    fs::write(root.join("usr/bin/tool"), "#!/bin/sh\n").unwrap();
    // A link2symlink chain: the name links to a hidden data file that carries the link count.
    // proot writes both links with absolute host paths.
    let (inter, data) = (
        root.join("usr/lib/.l2s.libz0001"),
        root.join("usr/lib/.l2s.libz0001.0002"),
    );
    fs::write(&data, "zlib\n").unwrap();
    symlink(&data, &inter).unwrap();
    symlink(&inter, root.join("usr/lib/libz.so")).unwrap();
    fs::create_dir_all(shared).unwrap();
    fs::write(shared.join("note"), "from the host\n").unwrap();
}

#[test]
fn the_dispatcher_answers_as_the_guests_kernel_would() {
    let base = std::env::temp_dir().join(format!("droidc-launch-dispatch-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();
    let base = fs::canonicalize(&base).unwrap();
    let (root, shared) = (base.join("rootfs"), base.join("host-side"));
    tree(&root, &shared);

    let st = state();
    st.cfg.root = leak(root.to_str().unwrap());
    st.cfg.binds[0] = Bind {
        host: leak(shared.to_str().unwrap()),
        guest: b"/mnt/shared",
    };
    // As Selkie binds it: the guest's /proc is the host's.
    st.cfg.binds[1] = Bind {
        host: b"/proc",
        guest: b"/proc",
    };
    st.cfg.nbinds = 2;
    st.cfg.l2s_prefix = b".l2s.";
    st.cfg.exe = b"/usr/bin/tool";
    // SAFETY: plain getters.
    st.real = unsafe { [libc::getuid(), libc::getgid()] };
    st.fake = None;

    // ---- opening and reading -------------------------------------------------------------------
    assert_eq!(
        read_fd(open("/etc/os-release", libc::O_RDONLY)),
        "NAME=guest\n"
    );
    assert_eq!(
        read_fd(open("/etc/release", libc::O_RDONLY)),
        "NAME=guest\n"
    );
    assert_eq!(
        read_fd(open("/usr/release", libc::O_RDONLY)),
        "NAME=guest\n"
    );
    assert_eq!(read_fd(open("/bin/tool", libc::O_RDONLY)), "#!/bin/sh\n");
    assert_eq!(
        read_fd(open("/mnt/shared/note", libc::O_RDONLY)),
        "from the host\n"
    );
    assert_eq!(read_fd(open("/usr/lib/libz.so", libc::O_RDONLY)), "zlib\n");
    // The link a descriptor is of, by an empty name (Flatpak reads its directories' links so).
    let fd = open(
        "/etc/release",
        libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
    );
    assert!(fd >= 0);
    let mut text = [0u8; 64];
    // SAFETY: a NUL-terminated string and a buffer of the length given; then the descriptor.
    unsafe {
        let args = [
            fd as usize,
            c"".as_ptr() as usize,
            text.as_mut_ptr() as usize,
            text.len(),
            0,
            0,
        ];
        assert_eq!(dispatch(nr::READLINKAT, args), Some(15));
        libc::close(fd as i32);
    }
    assert_eq!(&text[..15], b"/etc/os-release");
    assert_eq!(open("", libc::O_RDONLY), -(libc::ENOENT as isize));
    // `..` stops at the guest's root, as it does at the kernel's.
    assert_eq!(
        read_fd(open("/../../etc/os-release", libc::O_RDONLY)),
        "NAME=guest\n"
    );
    assert_eq!(
        open("/etc/missing", libc::O_RDONLY),
        -(libc::ENOENT as isize)
    );
    assert_eq!(
        open("/etc/os-release/x", libc::O_RDONLY),
        -(libc::ENOTDIR as isize)
    );
    assert_eq!(
        open("/etc/release", libc::O_RDONLY | libc::O_NOFOLLOW),
        -(libc::ELOOP as isize)
    );
    assert_eq!(
        ask(nr::OPENAT, [CWD, 0, 0, 0, 0, 0]),
        -(libc::EFAULT as isize)
    );
    // The host's own files are not the guest's.
    assert_eq!(
        open(shared.join("note").to_str().unwrap(), libc::O_RDONLY),
        -(libc::ENOENT as isize)
    );

    // Creating: in the tree, in a bind, and exclusively over a dangling link.
    let fd = open("/tmp/new", libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL);
    assert!(fd >= 0);
    // SAFETY: the descriptor just opened.
    unsafe { libc::close(fd as i32) };
    assert!(root.join("tmp/new").is_file());
    assert_eq!(
        open("/tmp/new", libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL),
        -(libc::EEXIST as isize)
    );
    let fd = open("/mnt/shared/made", libc::O_WRONLY | libc::O_CREAT);
    assert!(fd >= 0);
    // SAFETY: as above.
    unsafe { libc::close(fd as i32) };
    assert!(shared.join("made").is_file());

    // openat2 is openat with its flags in a struct.
    let how = [libc::O_RDONLY as u64, 0, 0];
    let p = c("/etc/release");
    let fd = ask(
        nr::OPENAT2,
        [CWD, p.as_ptr() as usize, how.as_ptr() as usize, 24, 0, 0],
    );
    assert_eq!(read_fd(fd), "NAME=guest\n");
    assert_eq!(
        ask(nr::OPENAT2, [CWD, p.as_ptr() as usize, 0, 24, 0, 0]),
        -(libc::EINVAL as isize)
    );

    // Relative to a directory descriptor, and to the working directory.
    let dir = open("/etc", libc::O_RDONLY | libc::O_DIRECTORY);
    let name = c("os-release");
    let fd = ask(
        nr::OPENAT,
        [dir as usize, name.as_ptr() as usize, 0, 0, 0, 0],
    );
    assert_eq!(read_fd(fd), "NAME=guest\n");
    // SAFETY: the directory descriptor opened above.
    unsafe { libc::close(dir as i32) };

    // ---- stat --------------------------------------------------------------------------------
    let real = st.real;
    let s = stat("/etc/os-release", 0).unwrap();
    assert_eq!((s.st_size, s.st_uid, s.st_gid), (11, real[0], real[1]));
    assert_eq!(
        stat("/etc/release", libc::AT_SYMLINK_NOFOLLOW)
            .unwrap()
            .st_mode
            & libc::S_IFMT,
        libc::S_IFLNK
    );
    assert_eq!(
        stat("/etc/release", 0).unwrap().st_mode & libc::S_IFMT,
        libc::S_IFREG
    );
    assert_eq!(stat("/nowhere", 0).err(), Some(-(libc::ENOENT as isize)));
    // A link2symlink name is the file it stands for, with the chain's link count.
    let s = stat("/usr/lib/libz.so", libc::AT_SYMLINK_NOFOLLOW).unwrap();
    assert_eq!(
        (s.st_mode & libc::S_IFMT, s.st_nlink, s.st_size),
        (libc::S_IFREG, 2, 5)
    );
    // fstat by an empty path, and plain fstat.
    let fd = open("/etc/os-release", libc::O_RDONLY);
    let empty = c("");
    // SAFETY: zeroed stats to be overwritten.
    let (mut a, mut b): (libc::stat, libc::stat) =
        unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
    let args = [
        fd as usize,
        empty.as_ptr() as usize,
        &mut a as *mut _ as usize,
        libc::AT_EMPTY_PATH as usize,
        0,
        0,
    ];
    assert_eq!(ask(nr::NEWFSTATAT, args), 0);
    assert_eq!(
        ask(
            nr::FSTAT,
            [fd as usize, &mut b as *mut _ as usize, 0, 0, 0, 0]
        ),
        0
    );
    assert_eq!((a.st_ino, a.st_size), (b.st_ino, 11));
    // SAFETY: the descriptor opened above.
    unsafe { libc::close(fd as i32) };
    // statx.
    // SAFETY: zeroed is a valid statx to be overwritten.
    let mut sx: libc::statx = unsafe { std::mem::zeroed() };
    let p = c("/mnt/shared/note");
    let args = [
        CWD,
        p.as_ptr() as usize,
        0,
        libc::STATX_BASIC_STATS as usize,
        &mut sx as *mut _ as usize,
        0,
    ];
    assert_eq!(ask(nr::STATX, args), 0);
    assert_eq!((sx.stx_size, sx.stx_uid), (14, real[0]));

    // ---- who the guest is --------------------------------------------------------------------
    assert_eq!(ask(nr::GETUID, [0; 6]), real[0] as isize);
    assert_eq!(ask(nr::GETEGID, [0; 6]), real[1] as isize);
    assert_eq!(ask(nr::SETUID, [0; 6]), -(libc::EPERM as isize));
    st.fake = Some([0, 0]);
    for n in [
        nr::GETUID,
        nr::GETEUID,
        nr::GETGID,
        nr::GETEGID,
        nr::SETFSUID,
        nr::SETFSGID,
    ] {
        assert_eq!(ask(n, [0; 6]), 0, "call {n}");
    }
    let mut ids = [7u32; 3];
    let p = ids.as_mut_ptr() as usize;
    assert_eq!(ask(nr::GETRESUID, [p, p + 4, p + 8, 0, 0, 0]), 0);
    assert_eq!(ids, [0; 3]);
    assert_eq!(
        ask(nr::GETRESGID, [p, 0, p + 8, 0, 0, 0]),
        -(libc::EFAULT as isize)
    );
    let mut group = [9u32; 1];
    assert_eq!(
        ask(nr::GETGROUPS, [1, group.as_mut_ptr() as usize, 0, 0, 0, 0]),
        1
    );
    assert_eq!(group, [0]);
    // Root's own calls report success, as under proot's -0; files look root's.
    for n in [
        nr::SETUID,
        nr::SETGID,
        nr::SETREUID,
        nr::SETREGID,
        nr::SETRESUID,
        nr::SETRESGID,
        nr::SETGROUPS,
    ] {
        assert_eq!(ask(n, [0; 6]), 0, "call {n}");
    }
    assert_eq!(at1(nr::FCHOWNAT, "/etc/os-release", [0, 0, 0]), 0);
    let s = stat("/etc/os-release", 0).unwrap();
    assert_eq!((s.st_uid, s.st_gid), (0, 0));
    assert_eq!(
        root.join("etc/os-release").metadata().unwrap().uid(),
        real[0],
        "nothing changed on disk"
    );
    root_ignores_permission_bits(&root);
    st.fake = Some([1000, 1000]);
    assert_eq!(stat("/etc/os-release", 0).unwrap().st_uid, 1000);
    assert_eq!(ask(nr::GETUID, [0; 6]), 1000);
    st.fake = None;

    // ---- links ---------------------------------------------------------------------------------
    assert_eq!(readlink("/etc/release").unwrap(), "/etc/os-release");
    assert_eq!(readlink("/bin").unwrap(), "usr/bin");
    assert_eq!(readlink("/proc/self/exe").unwrap(), "/usr/bin/tool");
    assert_eq!(readlink("/etc/os-release"), Err(-(libc::EINVAL as isize)));
    assert_eq!(
        readlink("/usr/lib/libz.so"),
        Err(-(libc::EINVAL as isize)),
        "a chain is a regular file"
    );
    let (target, name) = (c("/etc/os-release"), c("/tmp/made-link"));
    assert_eq!(
        ask(
            nr::SYMLINKAT,
            [
                target.as_ptr() as usize,
                CWD,
                name.as_ptr() as usize,
                0,
                0,
                0
            ]
        ),
        0
    );
    assert_eq!(
        fs::read_link(root.join("tmp/made-link")).unwrap().to_str(),
        Some("/etc/os-release")
    );
    assert_eq!(
        read_fd(open("/tmp/made-link", libc::O_RDONLY)),
        "NAME=guest\n"
    );
    hard_links(&root);

    // ---- changing the tree ---------------------------------------------------------------------
    assert_eq!(at1(nr::MKDIRAT, "/tmp/dir", [0o755, 0, 0]), 0);
    assert_eq!(
        at1(nr::MKDIRAT, "/tmp/dir", [0o755, 0, 0]),
        -(libc::EEXIST as isize)
    );
    assert_eq!(two(nr::RENAMEAT2, "/tmp/new", "/tmp/dir/moved", 0), 0);
    assert!(root.join("tmp/dir/moved").is_file());
    assert_eq!(
        two(nr::RENAMEAT, "/tmp/dir/moved", "/mnt/shared/moved", 0),
        0
    );
    assert!(shared.join("moved").is_file());
    assert_eq!(at1(nr::FCHMODAT, "/mnt/shared/moved", [0o600, 0, 0]), 0);
    assert_eq!(
        shared
            .join("moved")
            .metadata()
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(at1(nr::FCHMODAT2, "/mnt/shared/moved", [0o640, 0, 0]), 0);
    assert_eq!(
        shared
            .join("moved")
            .metadata()
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o640
    );
    assert_eq!(
        at1(
            nr::FACCESSAT,
            "/mnt/shared/moved",
            [libc::R_OK as usize, 0, 0]
        ),
        0
    );
    assert_eq!(
        at1(
            nr::FACCESSAT2,
            "/mnt/shared/moved",
            [libc::X_OK as usize, 0, 0]
        ),
        -(libc::EACCES as isize)
    );
    assert_eq!(
        at1(nr::FACCESSAT, "/mnt/shared/gone", [0, 0, 0]),
        -(libc::ENOENT as isize)
    );
    let times = [libc::timespec {
        tv_sec: 1_000_000,
        tv_nsec: 0,
    }; 2];
    assert_eq!(
        at1(
            nr::UTIMENSAT,
            "/mnt/shared/moved",
            [times.as_ptr() as usize, 0, 0]
        ),
        0
    );
    assert_eq!(shared.join("moved").metadata().unwrap().mtime(), 1_000_000);
    assert_eq!(path1(nr::TRUNCATE, "/mnt/shared/note", [4, 0]), 0);
    assert_eq!(fs::read_to_string(shared.join("note")).unwrap(), "from");
    assert_eq!(at1(nr::UNLINKAT, "/mnt/shared/moved", [0, 0, 0]), 0);
    assert_eq!(
        at1(
            nr::UNLINKAT,
            "/tmp/dir",
            [libc::AT_REMOVEDIR as usize, 0, 0]
        ),
        0
    );
    assert!(!root.join("tmp/dir").exists());
    // Removing a link removes the link.
    assert_eq!(at1(nr::UNLINKAT, "/tmp/made-link", [0, 0, 0]), 0);
    assert!(root.join("etc/os-release").exists());
    // SAFETY: zeroed is a valid statfs to be overwritten.
    let mut sf: libc::statfs = unsafe { std::mem::zeroed() };
    assert_eq!(
        path1(nr::STATFS, "/etc", [&mut sf as *mut _ as usize, 0]),
        0
    );
    assert!(sf.f_bsize > 0);

    // ---- the working directory -----------------------------------------------------------------
    assert_eq!(path1(nr::CHDIR, "/home/user", [0, 0]), 0);
    assert_eq!(getcwd(), "/home/user");
    assert_eq!(std::env::current_dir().unwrap(), root.join("home/user"));
    assert_eq!(
        read_fd(open("../../etc/os-release", libc::O_RDONLY)),
        "NAME=guest\n"
    );
    assert_eq!(readlink("/proc/self/cwd").unwrap(), "/home/user");
    assert_eq!(path1(nr::CHDIR, "/mnt/shared", [0, 0]), 0);
    assert_eq!(getcwd(), "/mnt/shared");
    assert_eq!(read_fd(open("note", libc::O_RDONLY)), "from");
    let mut small = [0u8; 4];
    assert_eq!(
        ask(
            nr::GETCWD,
            [small.as_mut_ptr() as usize, small.len(), 0, 0, 0, 0]
        ),
        -(libc::ERANGE as isize)
    );
    assert_eq!(
        path1(nr::CHDIR, "/etc/os-release", [0, 0]),
        -(libc::ENOTDIR as isize)
    );
    assert_eq!(path1(nr::CHDIR, "/", [0, 0]), 0);
    assert_eq!(getcwd(), "/");
    // The guest may "chroot" to the root it has, and nowhere else.
    assert_eq!(path1(nr::CHROOT, "/", [0, 0]), 0);
    assert_eq!(path1(nr::CHROOT, "/etc", [0, 0]), -(libc::EPERM as isize));

    // ---- unix sockets --------------------------------------------------------------------------
    // SAFETY: sockets of this test's own, addresses built in local buffers.
    unsafe {
        let server = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
        let client = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
        let mut addr: libc::sockaddr_un = std::mem::zeroed();
        addr.sun_family = libc::AF_UNIX as u16;
        for (i, b) in b"/tmp/sock".iter().enumerate() {
            addr.sun_path[i] = *b as libc::c_char;
        }
        let (ptr, len) = (&addr as *const _ as usize, 2 + 10);
        assert_eq!(ask(nr::BIND, [server as usize, ptr, len, 0, 0, 0]), 0);
        assert!(root.join("tmp/sock").exists());
        assert_eq!(libc::listen(server, 1), 0);
        assert_eq!(ask(nr::CONNECT, [client as usize, ptr, len, 0, 0, 0]), 0);
        // accept is accept4 to the kernel: Android allows only the newer one.
        let accepted = ask(nr::ACCEPT, [server as usize, 0, 0, 0, 0, 0]);
        assert!(accepted >= 0, "accept: {accepted}");
        // sendto with no address is send.
        assert_eq!(
            ask(
                nr::SENDTO,
                [client as usize, b"hi".as_ptr() as usize, 2, 0, 0, 0]
            ),
            2
        );
        let mut buf = [0u8; 2];
        assert_eq!(libc::read(accepted as i32, buf.as_mut_ptr().cast(), 2), 2);
        assert_eq!(&buf, b"hi");
        // An address that is not a path (another family) goes through as it is.
        let inet = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        let mut any: libc::sockaddr_in = std::mem::zeroed();
        any.sin_family = libc::AF_INET as u16;
        any.sin_addr.s_addr = u32::from(std::net::Ipv4Addr::LOCALHOST).to_be();
        assert_eq!(
            ask(
                nr::BIND,
                [inet as usize, &any as *const _ as usize, 16, 0, 0, 0]
            ),
            0
        );
        for fd in [server, client, accepted as i32, inet] {
            libc::close(fd);
        }
    }

    // ---- signals -------------------------------------------------------------------------------
    // The guest's SIGSYS action is kept by the launcher, never installed: the launcher's stays.
    let mine: [usize; 4] = [0x1234, 0x0400_0004, 0, 0];
    let mut old = [9usize; 4];
    let sigsys = libc::SIGSYS as usize;
    assert_eq!(
        ask(
            nr::RT_SIGACTION,
            [
                sigsys,
                mine.as_ptr() as usize,
                old.as_mut_ptr() as usize,
                8,
                0,
                0
            ]
        ),
        0
    );
    assert_eq!(old, [0; 4]);
    assert_eq!(
        ask(
            nr::RT_SIGACTION,
            [sigsys, 0, old.as_mut_ptr() as usize, 8, 0, 0]
        ),
        0
    );
    assert_eq!(old, mine);
    assert_eq!(
        ask(nr::RT_SIGACTION, [sigsys, 0, 0, 4, 0, 0]),
        -(libc::EINVAL as isize)
    );
    st.guest_sigsys = [0; 4];
    // Another signal's action goes to the kernel, without SIGSYS in its mask.
    let all = [0usize, 0, 0, usize::MAX];
    let usr1 = libc::SIGUSR1 as usize;
    assert_eq!(
        ask(nr::RT_SIGACTION, [usr1, all.as_ptr() as usize, 0, 8, 0, 0]),
        0
    );
    assert_eq!(
        ask(
            nr::RT_SIGACTION,
            [usr1, 0, old.as_mut_ptr() as usize, 8, 0, 0]
        ),
        0
    );
    assert_eq!(old[3] & (1 << (libc::SIGSYS - 1)), 0);
    assert_ne!(old[3] & (1 << (libc::SIGUSR2 - 1)), 0);
    // Nor may a thread block it.
    let (every, mut now) = (u64::MAX, 0u64);
    let block = libc::SIG_BLOCK as usize;
    assert_eq!(
        ask(
            nr::RT_SIGPROCMASK,
            [block, &every as *const _ as usize, 0, 8, 0, 0]
        ),
        0
    );
    assert_eq!(
        ask(
            nr::RT_SIGPROCMASK,
            [block, 0, &mut now as *mut _ as usize, 8, 0, 0]
        ),
        0
    );
    assert_eq!(now & (1 << (libc::SIGSYS - 1)), 0);
    assert_ne!(now & (1 << (libc::SIGUSR2 - 1)), 0);
    let none = 0u64;
    let set = libc::SIG_SETMASK as usize;
    assert_eq!(
        ask(
            nr::RT_SIGPROCMASK,
            [set, &none as *const _ as usize, 0, 8, 0, 0]
        ),
        0
    );

    // ---- calls Android's filter traps and glibc does without -----------------------------------
    for n in [
        nr::RSEQ,
        nr::SET_ROBUST_LIST,
        nr::CLONE3,
        nr::EPOLL_PWAIT2,
        nr::OPEN_TREE,
        nr::GETXATTRAT,
    ] {
        assert_eq!(ask(n, [0; 6]), -(libc::ENOSYS as isize), "call {n}");
    }
    // fexecve by descriptor: libc falls back to the path under /proc/self/fd.
    assert_eq!(
        ask(nr::EXECVEAT, [0, 0, 0, 0, libc::AT_EMPTY_PATH as usize, 0]),
        -(libc::ENOSYS as isize)
    );
    // Starting a program that is not there fails before anything is replaced.
    assert_eq!(
        path1(nr::EXECVE, "/usr/bin/absent", [0, 0]),
        -(libc::ENOENT as isize)
    );

    old_calls(&root);
    fs::remove_dir_all(&base).unwrap();
}

/// The calls x86-64 had before the `at` family: Android traps them, and old or static programs
/// still make them.
#[cfg(target_arch = "x86_64")]
fn old_calls(root: &Path) {
    let p = |s: &str| c(s);
    let one = |n: i64, path: &str, b: usize, d: usize| {
        let path = p(path);
        ask(n as usize, [path.as_ptr() as usize, b, d, 0, 0, 0])
    };
    let fd = one(libc::SYS_open, "/etc/release", libc::O_RDONLY as usize, 0);
    assert_eq!(read_fd(fd), "NAME=guest\n");
    let fd = one(libc::SYS_creat, "/tmp/old", 0o644, 0);
    assert!(fd >= 0);
    // SAFETY: the descriptor just opened.
    unsafe { libc::close(fd as i32) };
    // SAFETY: zeroed is a valid stat to be overwritten.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let buf = &mut st as *mut _ as usize;
    assert_eq!(one(libc::SYS_stat, "/etc/release", buf, 0), 0);
    assert_eq!(st.st_mode & libc::S_IFMT, libc::S_IFREG);
    assert_eq!(one(libc::SYS_lstat, "/etc/release", buf, 0), 0);
    assert_eq!(st.st_mode & libc::S_IFMT, libc::S_IFLNK);
    assert_eq!(one(libc::SYS_access, "/tmp/old", libc::W_OK as usize, 0), 0);
    assert_eq!(one(libc::SYS_chmod, "/tmp/old", 0o600, 0), 0);
    assert_eq!(
        root.join("tmp/old")
            .metadata()
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let mut link = [0u8; 64];
    let n = one(
        libc::SYS_readlink,
        "/etc/release",
        link.as_mut_ptr() as usize,
        link.len(),
    );
    assert_eq!(&link[..n as usize], b"/etc/os-release");
    assert_eq!(one(libc::SYS_mkdir, "/tmp/olddir", 0o755, 0), 0);
    let (from, to) = (p("/tmp/old"), p("/tmp/olddir/renamed"));
    let pair = [from.as_ptr() as usize, to.as_ptr() as usize, 0, 0, 0, 0];
    assert_eq!(ask(libc::SYS_rename as usize, pair), 0);
    let (target, name) = (p("renamed"), p("/tmp/olddir/link"));
    let pair = [target.as_ptr() as usize, name.as_ptr() as usize, 0, 0, 0, 0];
    assert_eq!(ask(libc::SYS_symlink as usize, pair), 0);
    assert!(root.join("tmp/olddir/link").exists());
    let (from, to) = (p("/tmp/olddir/renamed"), p("/tmp/olddir/hard"));
    let pair = [from.as_ptr() as usize, to.as_ptr() as usize, 0, 0, 0, 0];
    assert_eq!(ask(libc::SYS_link as usize, pair), 0);
    for name in [
        "/tmp/olddir/link",
        "/tmp/olddir/hard",
        "/tmp/olddir/renamed",
    ] {
        assert_eq!(one(libc::SYS_unlink, name, 0, 0), 0, "{name}");
    }
    assert_eq!(one(libc::SYS_rmdir, "/tmp/olddir", 0, 0), 0);
    assert!(!root.join("tmp/olddir").exists());
    // Calls with no path, whose replacements the launcher only renumbers.
    let mut fds = [0i32; 2];
    assert_eq!(
        ask(
            libc::SYS_pipe as usize,
            [fds.as_mut_ptr() as usize, 0, 0, 0, 0, 0]
        ),
        0
    );
    assert_eq!(
        ask(
            libc::SYS_dup2 as usize,
            [fds[0] as usize, fds[1] as usize, 0, 0, 0, 0]
        ),
        fds[1] as isize
    );
    assert_eq!(
        ask(libc::SYS_getpgrp as usize, [0; 6]),
        unsafe { libc::getpgrp() } as isize
    );
    for fd in fds {
        // SAFETY: the pipe's descriptors.
        unsafe { libc::close(fd) };
    }
}

/// Under `-0`. (Run by root itself this shows only that nothing is left changed; CI is not root.)
fn root_ignores_permission_bits(root: &Path) {
    let host = |guest: &str| root.join(guest.trim_start_matches('/'));
    let chmod = |guest: &str, mode: u32| {
        fs::set_permissions(host(guest), fs::Permissions::from_mode(mode)).unwrap();
    };
    let mode = |guest: &str| fs::metadata(host(guest)).unwrap().permissions().mode() & 0o7777;
    // A directory as bootc images have them, and two files nobody may write or read.
    fs::create_dir_all(host("/ro/sub")).unwrap();
    fs::create_dir_all(host("/ro2")).unwrap();
    fs::write(host("/ro/file"), "old\n").unwrap();
    fs::write(host("/ro/shadow"), "secret\n").unwrap();
    chmod("/ro/file", 0o444);
    chmod("/ro/shadow", 0);
    for d in ["/ro/sub", "/ro", "/ro2"] {
        chmod(d, 0o555);
    }

    let fd = open("/ro/new", libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY);
    assert!(fd >= 0, "create: {fd}");
    // SAFETY: the descriptor just opened.
    unsafe { libc::close(fd as i32) };
    assert_eq!(read_fd(open("/ro/shadow", libc::O_RDONLY)), "secret\n");
    let fd = open("/ro/file", libc::O_WRONLY | libc::O_TRUNC);
    assert!(fd >= 0, "write: {fd}");
    // SAFETY: as above.
    unsafe { libc::close(fd as i32) };
    assert_eq!(two(nr::RENAMEAT, "/ro/new", "/ro2/moved", 0), 0);
    assert_eq!(two(nr::RENAMEAT, "/ro/sub", "/ro2/sub", 0), 0);
    assert_eq!(two(nr::LINKAT, "/ro2/moved", "/ro/linked", 0), 0);
    assert_eq!(two(nr::LINKAT, "/ro/linked", "/ro/linked2", 0), 0);
    let gone = CString::new("/ro2/moved").unwrap();
    // SAFETY: a NUL-terminated string.
    let r = unsafe {
        dispatch(
            nr::UNLINKAT,
            [libc::AT_FDCWD as usize, gone.as_ptr() as usize, 0, 0, 0, 0],
        )
    };
    assert_eq!(r, Some(0));
    assert_eq!(
        stat("/ro/linked2", libc::AT_SYMLINK_NOFOLLOW)
            .unwrap()
            .st_nlink,
        2
    );

    // Every mode is as it was.
    for (name, want) in [
        ("/ro", 0o555),
        ("/ro2", 0o555),
        ("/ro2/sub", 0o555),
        ("/ro/file", 0o444),
        ("/ro/shadow", 0),
    ] {
        assert_eq!(mode(name), want, "{name}");
    }
    // A guest that is not root is refused, unless the test is run by root.
    // SAFETY: a plain getter.
    if unsafe { libc::getuid() } != 0 {
        state().fake = Some([1000, 1000]);
        assert_eq!(
            open("/ro/no", libc::O_CREAT | libc::O_WRONLY),
            -(libc::EACCES as isize)
        );
        state().fake = Some([0, 0]);
    }
    for d in ["/ro2/sub", "/ro", "/ro2"] {
        chmod(d, 0o755);
    }
}

/// Hard links under `--link2symlink`: made as proot makes them, so that a name is a regular file
/// with the right count to the guest and a chain of symlinks on disk.
fn hard_links(root: &Path) {
    let st = state();
    let host = |guest: &str| root.join(guest.trim_start_matches('/'));
    let seen = |guest: &str| {
        let s = stat(guest, libc::AT_SYMLINK_NOFOLLOW).unwrap();
        (s.st_mode & libc::S_IFMT, s.st_nlink, s.st_ino)
    };
    let target = |p: &Path| fs::read_link(p).unwrap().to_str().unwrap().to_string();
    let tmp = root.join("tmp").to_str().unwrap().to_string();

    // A nameless file that a link is to name can't be had, so callers use a named one; one that
    // never gets a name can.
    assert_eq!(
        open("/tmp", libc::O_TMPFILE | libc::O_RDWR),
        -(libc::EOPNOTSUPP as isize)
    );
    let fd = open("/tmp", libc::O_TMPFILE | libc::O_RDWR | libc::O_EXCL);
    assert!(fd >= 0, "{fd}");
    // Nor can that one be linked by its descriptor; an ordinary file can, before and after it is in
    // a chain. The link in /proc is never what gets the second name.
    let by_fd = |fd: isize, to: &str| {
        let name = format!("/proc/self/fd/{fd}");
        two(nr::LINKAT, &name, to, libc::AT_SYMLINK_FOLLOW as usize)
    };
    assert_eq!(by_fd(fd, "/tmp/nameless"), -(libc::ENOENT as isize));
    // SAFETY: the descriptor just opened.
    unsafe { libc::close(fd as i32) };
    fs::write(host("/tmp/opened"), "opened\n").unwrap();
    let fd = open("/tmp/opened", libc::O_RDONLY);
    assert_eq!(by_fd(fd, "/tmp/opened2"), 0);
    assert_eq!(by_fd(fd, "/tmp/opened3"), 0);
    assert_eq!(read_fd(fd), "opened\n");
    for name in ["/tmp/opened", "/tmp/opened2", "/tmp/opened3"] {
        assert_eq!(seen(name).1, 3, "{name}");
        assert_eq!(target(&host(name)), format!("{tmp}/.l2s.opened0001"));
    }

    // The first link moves the file aside and leaves two names for it.
    assert_eq!(two(nr::LINKAT, "/tmp/new", "/tmp/hard", 0), 0);
    let inter = format!("{tmp}/.l2s.new0001");
    assert_eq!(target(&host("/tmp/new")), inter);
    assert_eq!(target(&host("/tmp/hard")), inter);
    assert_eq!(target(Path::new(&inter)), format!("{inter}.0002"));
    assert!(fs::symlink_metadata(format!("{inter}.0002"))
        .unwrap()
        .is_file());
    let (kind, links, inode) = seen("/tmp/new");
    assert_eq!((kind, links), (libc::S_IFREG, 2));
    assert_eq!(seen("/tmp/hard"), (libc::S_IFREG, 2, inode));
    assert_eq!(
        read_fd(open("/tmp/hard", libc::O_RDONLY)),
        read_fd(open("/tmp/new", libc::O_RDONLY))
    );
    // Writing through one name is seen through the other.
    let fd = open("/tmp/hard", libc::O_WRONLY | libc::O_TRUNC);
    // SAFETY: a write to the descriptor just opened, then closing it.
    unsafe {
        assert_eq!(libc::write(fd as i32, b"both\n".as_ptr().cast(), 5), 5);
        libc::close(fd as i32);
    }
    assert_eq!(read_fd(open("/tmp/new", libc::O_RDONLY)), "both\n");

    // More links, from either name, by a symlink that is followed, and in another directory.
    assert_eq!(two(nr::LINKAT, "/tmp/hard", "/tmp/third", 0), 0);
    assert_eq!(target(Path::new(&inter)), format!("{inter}.0003"));
    assert!(!Path::new(&format!("{inter}.0002")).exists());
    symlink("/tmp/third", host("/tmp/to-third")).unwrap();
    assert_eq!(
        two(
            nr::LINKAT,
            "/tmp/to-third",
            "/home/user/fourth",
            libc::AT_SYMLINK_FOLLOW as usize
        ),
        0
    );
    assert_eq!(target(&host("/home/user/fourth")), inter);
    for name in ["/tmp/new", "/tmp/hard", "/tmp/third", "/home/user/fourth"] {
        assert_eq!(seen(name), (libc::S_IFREG, 4, inode), "{name}");
    }
    // Without the flag it is the symlink that gets a second name: here, a symlink that says the same.
    assert_eq!(two(nr::LINKAT, "/tmp/to-third", "/tmp/link-twin", 0), 0);
    assert_eq!(target(&host("/tmp/link-twin")), "/tmp/third");
    assert_eq!(target(&host("/tmp/to-third")), "/tmp/third");
    assert_eq!(read_fd(open("/tmp/link-twin", libc::O_RDONLY)), "both\n");
    assert_eq!(at1(nr::UNLINKAT, "/tmp/link-twin", [0, 0, 0]), 0);
    assert_eq!(at1(nr::UNLINKAT, "/tmp/to-third", [0, 0, 0]), 0);
    assert_eq!(seen("/tmp/new").1, 4);

    // What link(2) refuses.
    assert_eq!(
        two(nr::LINKAT, "/tmp/new", "/tmp/hard", 0),
        -(libc::EEXIST as isize)
    );
    assert_eq!(
        two(nr::LINKAT, "/tmp/absent", "/tmp/x", 0),
        -(libc::ENOENT as isize)
    );
    assert_eq!(
        two(nr::LINKAT, "/usr", "/tmp/x", 0),
        -(libc::EPERM as isize)
    );
    assert_eq!(
        two(nr::LINKAT, "/tmp/new", "/tmp/absent/x", 0),
        -(libc::ENOENT as isize)
    );
    assert_eq!(seen("/tmp/new").1, 4, "a refused link changes no count");

    // A name removed, and a name replaced by a rename, each take one off the count.
    assert_eq!(at1(nr::UNLINKAT, "/tmp/third", [0, 0, 0]), 0);
    assert_eq!(seen("/tmp/new"), (libc::S_IFREG, 3, inode));
    fs::write(host("/tmp/other"), "other\n").unwrap();
    assert_eq!(two(nr::RENAMEAT, "/tmp/other", "/home/user/fourth", 0), 0);
    assert_eq!(
        read_fd(open("/home/user/fourth", libc::O_RDONLY)),
        "other\n"
    );
    assert_eq!(seen("/tmp/new"), (libc::S_IFREG, 2, inode));
    assert_eq!(target(Path::new(&inter)), format!("{inter}.0002"));
    // A rename that must not replace leaves the chain as it is.
    fs::write(host("/tmp/other"), "other\n").unwrap();
    assert_eq!(
        two(nr::RENAMEAT2, "/tmp/other", "/tmp/hard", 1), // RENAME_NOREPLACE
        -(libc::EEXIST as isize)
    );
    assert_eq!(seen("/tmp/hard"), (libc::S_IFREG, 2, inode));
    // A name of the chain renamed is still one of its names.
    assert_eq!(two(nr::RENAMEAT, "/tmp/hard", "/tmp/moved", 0), 0);
    assert_eq!(seen("/tmp/moved"), (libc::S_IFREG, 2, inode));
    // The last names take the file with them.
    assert_eq!(at1(nr::UNLINKAT, "/tmp/moved", [0, 0, 0]), 0);
    assert_eq!(target(Path::new(&inter)), format!("{inter}.0001"));
    assert_eq!(seen("/tmp/new"), (libc::S_IFREG, 1, inode));
    assert_eq!(at1(nr::UNLINKAT, "/tmp/new", [0, 0, 0]), 0);
    for left in [
        inter.clone(),
        format!("{inter}.0001"),
        format!("{inter}.0002"),
    ] {
        assert!(fs::symlink_metadata(&left).is_err(), "{left} is left");
    }

    // A second file of the same name gets the next free chain, and with a directory for the chains
    // (proot's PROOT_L2S_DIR) the files go there, out of the way of `rm -r`.
    fs::write(host("/tmp/new"), "again\n").unwrap();
    symlink("elsewhere", format!("{tmp}/.l2s.new0001")).unwrap();
    assert_eq!(two(nr::LINKAT, "/tmp/new", "/tmp/hard", 0), 0);
    assert_eq!(target(&host("/tmp/hard")), format!("{tmp}/.l2s.new0002"));
    fs::remove_file(format!("{tmp}/.l2s.new0001")).unwrap();
    let store = root.join("mnt/l2s");
    fs::create_dir(&store).unwrap();
    st.cfg.l2s_dir = leak(store.to_str().unwrap());
    st.cfg.l2s_prefix = b".proot.l2s.";
    fs::write(host("/home/user/kept"), "kept\n").unwrap();
    assert_eq!(two(nr::LINKAT, "/home/user/kept", "/tmp/kept2", 0), 0);
    let inter = format!("{}/.proot.l2s.kept0001", store.display());
    assert_eq!(target(&host("/home/user/kept")), inter);
    assert_eq!(target(&host("/tmp/kept2")), inter);
    assert_eq!(read_fd(open("/tmp/kept2", libc::O_RDONLY)), "kept\n");
    assert_eq!(seen("/home/user/kept").1, 2);
    // Chains of the other prefix are still chains.
    assert_eq!(seen("/tmp/hard").1, 2);
    assert_eq!(at1(nr::UNLINKAT, "/home/user/kept", [0, 0, 0]), 0);
    assert_eq!(at1(nr::UNLINKAT, "/tmp/kept2", [0, 0, 0]), 0);
    assert_eq!(fs::read_dir(&store).unwrap().count(), 0);
    st.cfg.l2s_dir = b"";
    st.cfg.l2s_prefix = b".l2s.";
    // Removing a directory is not about links.
    assert_eq!(at1(nr::MKDIRAT, "/tmp/plain-dir", [0o755, 0, 0]), 0);
    assert_eq!(
        at1(
            nr::UNLINKAT,
            "/tmp/plain-dir",
            [libc::AT_REMOVEDIR as usize, 0, 0]
        ),
        0
    );
}

#[cfg(not(target_arch = "x86_64"))]
fn old_calls(_root: &Path) {}
