//! Loads the built shim into a child process with `LD_PRELOAD` and opens `/proc/PID/root` as a portal does,
//! with a fake spawn-server on an abstract socket. The child is this test binary itself (the `helper`
//! test). droidc's `tests/bwrap.rs` has the real server and sandboxes.

use std::ffi::CString;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::Command;

const INFO: &str = "[Application]\nname=org.example.App\n";

/// The built shim. `cargo test` does not build a cdylib for an integration test, so build it here.
fn shim() -> PathBuf {
    static BUILT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| {
            let mut build =
                Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
            build.args([
                "build",
                "-p",
                "procshim",
                "--manifest-path",
                concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"),
            ]);
            if !cfg!(debug_assertions) {
                build.arg("--release");
            }
            assert!(
                build.status().expect("run cargo").success(),
                "cargo build -p procshim failed"
            );
            let exe = std::env::current_exe().unwrap();
            exe.ancestors()
                .map(|dir| dir.join("libprocshim.so"))
                .find(|so| so.is_file())
                .unwrap_or_else(|| panic!("libprocshim.so not found above {}", exe.display()))
        })
        .clone()
}

/// `open` or `openat`, and what came of it: the text, `directory`, or `errno N`.
fn opened(dir: Option<libc::c_int>, path: &str, flags: libc::c_int) -> (libc::c_int, String) {
    let c = CString::new(path).unwrap();
    // SAFETY: plain libc calls on a string and descriptors owned here.
    let fd = unsafe {
        match dir {
            Some(dir) => libc::openat(dir, c.as_ptr(), flags),
            None => libc::open(c.as_ptr(), flags),
        }
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error().raw_os_error().unwrap();
        return (fd, format!("errno {e}"));
    }
    if flags & libc::O_DIRECTORY != 0 {
        return (fd, "directory".into());
    }
    let mut text = String::new();
    // SAFETY: the descriptor just opened.
    unsafe { std::fs::File::from_raw_fd(fd) }
        .read_to_string(&mut text)
        .unwrap();
    (-1, text.replace('\n', "|"))
}

/// Child half: a portal looking up `PROCSHIM_PID`. Does nothing when run as an ordinary test.
#[test]
fn helper() {
    let Some(pid) = std::env::var("PROCSHIM_PID").ok() else {
        return;
    };
    let ns_pid = || {
        let (_, status) = opened(None, &format!("/proc/{pid}/status"), libc::O_RDONLY);
        let line = status.split('|').find(|l| l.starts_with("NSpid:"));
        line.unwrap().replace('\t', " ")
    };
    println!();
    println!("before: {}", ns_pid());
    let (dir, root) = opened(
        None,
        &format!("/proc/{pid}/root"),
        libc::O_RDONLY | libc::O_NONBLOCK | libc::O_DIRECTORY | libc::O_CLOEXEC,
    );
    println!("root: {root}");
    if dir >= 0 {
        println!("in it: {}", opened(Some(dir), ".flatpak-info", 0).1);
    }
    let whole = format!("/proc/{pid}/root/.flatpak-info");
    println!("whole: {}", opened(None, &whole, libc::O_CLOEXEC).1);
    println!("after: {}", ns_pid());
}

/// Answers every question with `identity`, and the info for a Flatpak. Ends with the test.
fn server(name: &str, identity: &'static str) {
    let l = UnixListener::bind_addr(&SocketAddr::from_abstract_name(name).unwrap()).unwrap();
    std::thread::spawn(move || {
        for c in l.incoming() {
            let mut c = c.unwrap();
            c.write_all(b"{\"waiting\":\"\"}\n").unwrap();
            let mut question = String::new();
            BufReader::new(&c).read_line(&mut question).unwrap();
            assert!(question.starts_with("{\"identify\":"), "{question}");
            let line = format!("{{\"identity\":\"{identity}\"}}\n");
            if identity == "flatpak" {
                send_with_file(&c, line.as_bytes());
            } else {
                c.write_all(line.as_bytes()).unwrap();
            }
        }
    });
}

fn send_with_file(sock: &UnixStream, line: &[u8]) {
    use std::io::Seek;
    // SAFETY: a new memfd, and a sendmsg with buffers that outlive the call.
    unsafe {
        let mut f = std::fs::File::from_raw_fd(libc::memfd_create(c"info".as_ptr(), 0));
        f.write_all(INFO.as_bytes()).unwrap();
        f.rewind().unwrap();
        let mut control = [0u64; 8];
        let mut iov = libc::iovec {
            iov_base: line.as_ptr() as *mut _,
            iov_len: line.len(),
        };
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = libc::CMSG_SPACE(4) as _;
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(4) as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(c).cast::<libc::c_int>(), f.as_raw_fd());
        assert_eq!(
            libc::sendmsg(sock.as_raw_fd(), &msg, 0),
            line.len() as isize
        );
    }
}

/// What a portal finds out about this test's own process, whose real root has no `.flatpak-info`.
fn look_up(spawner: Option<&str>) -> Vec<String> {
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .args(["--exact", "helper", "--nocapture", "--test-threads=1"])
        .env("LD_PRELOAD", shim())
        .env("PROCSHIM_PID", std::process::id().to_string())
        .env_remove("DROIDC_SPAWNER");
    if let Some(name) = spawner {
        child.env("DROIDC_SPAWNER", name);
    }
    let out = child.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .filter(|l| {
            ["before", "root", "in it", "whole", "after"]
                .iter()
                .any(|k| l.starts_with(&format!("{k}: ")))
        })
        .map(String::from)
        .collect()
}

fn name(tag: &str) -> String {
    format!("procshim-test-{tag}-{}", std::process::id())
}

/// This process's own `NSpid` line, which has more than one number in a container.
fn own_ns_pid() -> String {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with("NSpid:")).unwrap();
    line.replace('\t', " ")
}

#[test]
fn a_flatpak_shows_its_info_and_a_second_pid() {
    let name = name("flatpak");
    server(&name, "flatpak");
    let info = INFO.replace('\n', "|");
    let one = own_ns_pid();
    let two = match one.split(' ').collect::<Vec<_>>()[..] {
        [key, pid] => format!("{key} {pid} {pid}"),
        _ => one.clone(),
    };
    assert_eq!(
        look_up(Some(&name)),
        [
            format!("before: {one}"),
            "root: directory".into(),
            format!("in it: {info}"),
            format!("whole: {info}"),
            format!("after: {two}"),
        ]
    );
}

#[test]
fn the_guests_own_programs_have_no_info() {
    let name = name("guest");
    server(&name, "guest");
    let missing = format!("errno {}", libc::ENOENT);
    let ns = own_ns_pid();
    let expected = [
        format!("before: {ns}"),
        "root: directory".into(),
        format!("in it: {missing}"),
        format!("whole: {missing}"),
        format!("after: {ns}"),
    ];
    assert_eq!(look_up(Some(&name)), expected);
    // And nothing changes where droidc has no spawn-server.
    assert_eq!(look_up(None), expected);
}

/// "No such file" would make a sandboxed app whose identity is lost a program outside any sandbox.
#[test]
fn a_process_nobody_can_place_is_refused() {
    let refused = format!("errno {}", libc::EACCES);
    let ns = own_ns_pid();
    let expected = [
        format!("before: {ns}"),
        format!("root: {refused}"),
        format!("whole: {refused}"),
        format!("after: {ns}"),
    ];
    let unknown = name("unknown");
    server(&unknown, "unknown");
    assert_eq!(look_up(Some(&unknown)), expected);
    // Nor does a server that has gone make everyone a program of the guest's.
    assert_eq!(look_up(Some(&name("gone"))), expected);
}

#[test]
fn opens_allocate_nothing_while_the_programs_allocator_starts() {
    // A program that replaces malloc and refuses every allocation while it opens files (Bun's
    // mimalloc starting up on aarch64, droidc #221); see usbshim's tests/startup-malloc.c.
    let dir = std::env::temp_dir().join(format!("procshim-startup-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("startup-malloc");
    let status = Command::new(std::env::var_os("CC").unwrap_or_else(|| "cc".into()))
        .arg("-O1")
        .arg("-o")
        .arg(&exe)
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../usbshim/tests/startup-malloc.c"
        ))
        .status()
        .expect("run cc");
    assert!(status.success(), "cc startup-malloc.c failed");
    let out = Command::new(&exe)
        .args([
            "/proc/self/stat",
            "/sys/kernel/mm/transparent_hugepage/hpage_pmd_size",
            "/no/such/file",
            "/proc/1/status",
        ])
        .env("LD_PRELOAD", shim())
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
