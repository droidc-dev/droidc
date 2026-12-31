//! Loads the built shim into a child process with `LD_PRELOAD` and does what lavapipe and gamescope
//! do: open the udmabuf device, wrap a memfd, map the result, and poll it. The child is this test
//! binary itself (the `helper` test); `BUFSHIM_UDMABUF` names a device path that does not exist.

use std::path::PathBuf;
use std::process::Command;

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
                "bufshim",
                "--manifest-path",
                concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"),
            ]);
            if !cfg!(debug_assertions) {
                build.arg("--release");
            }
            assert!(
                build.status().expect("run cargo").success(),
                "cargo build -p bufshim failed"
            );
            let exe = std::env::current_exe().unwrap();
            exe.ancestors()
                .map(|dir| dir.join("libbufshim.so"))
                .find(|so| so.is_file())
                .unwrap_or_else(|| panic!("libbufshim.so not found above {}", exe.display()))
        })
        .clone()
}

const CREATE: libc::c_ulong = 0x4018_7542;
const CREATE_LIST: libc::c_ulong = 0x4008_7543;
const EXPORT_SYNC_FILE: libc::c_ulong = 0xc008_6202;

#[repr(C)]
struct Create {
    memfd: u32,
    flags: u32,
    offset: u64,
    size: u64,
}

#[repr(C)]
struct CreateList {
    flags: u32,
    count: u32,
    memfd: u32,
    pad: u32,
    offset: u64,
    size: u64,
}

fn last_errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap()
}

/// Child half: runs the scenario `BUFSHIM_HELPER` names and prints one line per result. Does
/// nothing when run as an ordinary test.
#[test]
fn helper() {
    let Some(what) = std::env::var_os("BUFSHIM_HELPER") else {
        return;
    };
    println!();
    let device = std::ffi::CString::new(std::env::var("BUFSHIM_UDMABUF").unwrap()).unwrap();
    // SAFETY: plain libc calls on strings, fds and mappings owned here.
    unsafe {
        let page = libc::sysconf(libc::_SC_PAGESIZE) as usize;
        let dev = libc::open(device.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
        if dev < 0 {
            println!("open err {}", last_errno());
            return;
        }
        println!("open ok");
        let memfd = libc::memfd_create(c"pixels".as_ptr(), libc::MFD_ALLOW_SEALING);
        assert!(memfd >= 0);
        assert_eq!(libc::ftruncate(memfd, 2 * page as i64), 0);
        assert_eq!(
            libc::fcntl(memfd, libc::F_ADD_SEALS, libc::F_SEAL_SHRINK),
            0
        );
        let mut whole = Create {
            memfd: memfd as u32,
            flags: 1,
            offset: 0,
            size: 2 * page as u64,
        };
        match what.to_str().unwrap() {
            "part" => {
                whole.offset = page as u64;
                whole.size = page as u64;
                let r = libc::ioctl(dev, CREATE, &whole);
                println!("part {r} {}", last_errno());
            }
            "two" => {
                // The head says two items; only one fits this struct, and the shim must not read on.
                let list = CreateList {
                    flags: 1,
                    count: 2,
                    memfd: memfd as u32,
                    pad: 0,
                    offset: 0,
                    size: 2 * page as u64,
                };
                let r = libc::ioctl(dev, CREATE_LIST, &list);
                println!("two {r} {}", last_errno());
            }
            "other" => {
                // A udmabuf request on a file that is no marker goes to the kernel.
                let r = libc::ioctl(memfd, CREATE, &whole);
                println!("other {r} {}", last_errno());
            }
            "fence" => {
                let buf = libc::ioctl(dev, CREATE, &whole);
                assert!(buf >= 0);
                let mut export = [3i32, -1]; // struct dma_buf_export_sync_file: DMA_BUF_SYNC_RW, fd
                println!("fence {}", libc::ioctl(buf, EXPORT_SYNC_FILE, &mut export));
                let mut p = libc::pollfd {
                    fd: export[1],
                    events: libc::POLLIN,
                    revents: 0,
                };
                // Signalled, and still so for whoever waits next.
                for _ in 0..2 {
                    println!("signalled {} {}", libc::poll(&mut p, 1, 0), p.revents);
                }
                println!(
                    "cloexec {}",
                    libc::fcntl(export[1], libc::F_GETFD) & libc::FD_CLOEXEC
                );
                // Neither a memfd that may still shrink nor the device itself has one.
                let loose = libc::memfd_create(c"loose".as_ptr(), libc::MFD_ALLOW_SEALING);
                for fd in [loose, dev] {
                    let r = libc::ioctl(fd, EXPORT_SYNC_FILE, &mut export);
                    println!("refused {r} {}", last_errno());
                }
            }
            how => {
                let buf = if how == "list" {
                    let list = CreateList {
                        flags: 0,
                        count: 1,
                        memfd: memfd as u32,
                        pad: 0,
                        offset: 0,
                        size: 2 * page as u64,
                    };
                    libc::ioctl(dev, CREATE_LIST, &list)
                } else {
                    libc::ioctl(dev, CREATE, &whole)
                };
                if buf < 0 {
                    println!("create err {}", last_errno());
                    return;
                }
                let cloexec = libc::fcntl(buf, libc::F_GETFD) & libc::FD_CLOEXEC;
                println!("create ok cloexec={cloexec}");
                // What the producer draws into the memfd, the consumer reads from the buffer.
                let w = libc::mmap(
                    std::ptr::null_mut(),
                    2 * page,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    memfd,
                    0,
                );
                assert_ne!(w, libc::MAP_FAILED);
                *(w as *mut u8).add(page + 5) = 0xa7;
                libc::close(memfd);
                let r = libc::mmap(
                    std::ptr::null_mut(),
                    2 * page,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    buf,
                    0,
                );
                assert_ne!(r, libc::MAP_FAILED);
                println!("shared {:#x}", *(r as *const u8).add(page + 5));

                // A compositor polls the buffer; it is ready at once, once.
                let ep = libc::epoll_create1(libc::EPOLL_CLOEXEC);
                let mut ev = libc::epoll_event {
                    events: libc::EPOLLIN as u32,
                    u64: 0xfeed,
                };
                println!(
                    "add {}",
                    libc::epoll_ctl(ep, libc::EPOLL_CTL_ADD, buf, &mut ev)
                );
                let mut got = [libc::epoll_event { events: 0, u64: 0 }; 4];
                let n = libc::epoll_wait(ep, got.as_mut_ptr(), 4, 1000);
                let data = got[0].u64;
                println!("ready {n} {data:#x}");
                println!("again {}", libc::epoll_wait(ep, got.as_mut_ptr(), 4, 50));
                println!(
                    "del {}",
                    libc::epoll_ctl(ep, libc::EPOLL_CTL_DEL, buf, std::ptr::null_mut())
                );
                println!(
                    "del-again {} {}",
                    libc::epoll_ctl(ep, libc::EPOLL_CTL_DEL, buf, std::ptr::null_mut()),
                    last_errno()
                );
                // The number is polled again after a close that skipped the removal.
                println!(
                    "add {}",
                    libc::epoll_ctl(ep, libc::EPOLL_CTL_ADD, buf, &mut ev)
                );
                println!(
                    "add {}",
                    libc::epoll_ctl(ep, libc::EPOLL_CTL_ADD, buf, &mut ev)
                );
                println!("ready {}", libc::epoll_wait(ep, got.as_mut_ptr(), 4, 1000));
            }
        }
    }
}

/// Runs the helper for `what`, with the shim preloaded or not, and returns what it printed.
fn run(what: &str, preload: bool) -> Vec<String> {
    let dir = std::env::temp_dir().join(format!("bufshim-test-{}", std::process::id()));
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .args(["--exact", "helper", "--nocapture", "--test-threads=1"])
        .env("BUFSHIM_HELPER", what)
        .env("BUFSHIM_UDMABUF", dir.join("no-such-device/udmabuf"));
    if preload {
        child.env("LD_PRELOAD", shim());
    }
    let out = child.output().expect("run the helper");
    assert!(
        out.status.success(),
        "helper failed: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let known = [
        "open",
        "create",
        "shared",
        "add",
        "ready",
        "again",
        "del",
        "part",
        "two",
        "other",
        "fence",
        "signalled",
        "cloexec",
        "refused",
    ];
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| known.iter().any(|k| l.split([' ', '-']).next() == Some(k)))
        .map(str::to_string)
        .collect()
}

#[test]
fn without_the_shim_the_device_is_missing() {
    assert_eq!(run("create", false), [format!("open err {}", libc::ENOENT)]);
}

#[test]
fn a_memfd_is_handed_out_as_the_buffer_and_polls_ready() {
    assert_eq!(
        run("create", true),
        [
            "open ok",
            "create ok cloexec=1",
            "shared 0xa7",
            "add 0",
            "ready 1 0xfeed",
            "again 0",
            "del 0",
            // Nothing stands in for it any more, so this is the kernel's answer for a regular file.
            &format!("del-again -1 {}", libc::EPERM),
            "add 0",
            "add 0",
            "ready 1",
        ]
    );
}

#[test]
fn a_list_of_one_memfd_works_and_keeps_the_callers_flags() {
    let out = run("list", true);
    assert_eq!(out[..3], ["open ok", "create ok cloexec=0", "shared 0xa7"]);
}

#[test]
fn requests_a_duplicate_cannot_answer_are_refused() {
    assert_eq!(
        run("part", true),
        ["open ok", &format!("part -1 {}", libc::EINVAL)]
    );
    assert_eq!(
        run("two", true),
        ["open ok", &format!("two -1 {}", libc::EINVAL)]
    );
}

#[test]
fn a_buffer_exports_a_fence_that_has_signalled() {
    let refused = format!("refused -1 {}", libc::ENOTTY);
    assert_eq!(
        run("fence", true),
        [
            "open ok",
            "fence 0",
            "signalled 1 1",
            "signalled 1 1",
            "cloexec 1",
            &refused,
            &refused,
        ]
    );
}

#[test]
fn other_files_keep_the_kernels_answer() {
    assert_eq!(
        run("other", true),
        ["open ok", &format!("other -1 {}", libc::ENOTTY)]
    );
}
