//! Loads the built shim into a child process with `LD_PRELOAD` and uses a placeholder as a game
//! would an input device, while a fake host listens on an abstract socket, as Selkie does. The
//! child is this test binary itself (the `helper` test); `PADSHIM_DIR` moves `/dev/input/`.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener};
use std::path::PathBuf;
use std::process::Command;

fn shim() -> PathBuf {
    static BUILT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| {
            let mut build =
                Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
            build.args([
                "build",
                "-p",
                "padshim",
                "--manifest-path",
                concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"),
            ]);
            if !cfg!(debug_assertions) {
                build.arg("--release");
            }
            assert!(build.status().expect("run cargo").success());
            let exe = std::env::current_exe().unwrap();
            exe.ancestors()
                .map(|dir| dir.join("libpadshim.so"))
                .find(|so| so.is_file())
                .unwrap_or_else(|| panic!("libpadshim.so not found above {}", exe.display()))
        })
        .clone()
}

const fn ioc(dir: u64, nr: u64, size: u64) -> u64 {
    (dir << 30) | (size << 16) | (0x45 << 8) | nr
}

/// Child half: what a game does with `PADSHIM_OPEN`. Prints a line per step.
#[test]
fn helper() {
    let Some(path) = std::env::var_os("PADSHIM_OPEN") else {
        return;
    };
    println!();
    let c = std::ffi::CString::new(path.as_encoded_bytes()).unwrap();
    // SAFETY: plain libc calls on buffers owned here.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        assert_eq!(libc::stat(c.as_ptr(), &mut st), 0);
        println!(
            "stat chr={} major={} minor={}",
            st.st_mode & libc::S_IFMT == libc::S_IFCHR,
            libc::major(st.st_rdev),
            libc::minor(st.st_rdev)
        );
        let fd = libc::open(c.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
        if fd < 0 {
            println!("err {}", *libc::__errno_location());
            return;
        }
        let mut id = [0u16; 4];
        let r = libc::ioctl(fd, ioc(2, 0x02, 8) as _, id.as_mut_ptr());
        println!("id {r} {:04x} {:04x}", id[1], id[2]);
        let mut name = [0u8; 64];
        let r = libc::ioctl(fd, ioc(2, 0x06, 64) as _, name.as_mut_ptr());
        println!(
            "name {r} {}",
            String::from_utf8_lossy(&name[..(r - 1) as usize])
        );
        let mut keys = [0u8; 96];
        libc::ioctl(fd, ioc(2, 0x21, 96) as _, keys.as_mut_ptr());
        println!("keys {}", keys.iter().map(|b| b.count_ones()).sum::<u32>());
        let mut abs = [0i32; 6];
        libc::ioctl(fd, ioc(2, 0x40, 24) as _, abs.as_mut_ptr());
        println!("abs {} {}", abs[1], abs[2]);
        // Something that isn't evdev's still reaches the kernel.
        let mut pending = 0 as libc::c_int;
        println!(
            "fionread {}",
            libc::ioctl(fd, libc::FIONREAD as _, &mut pending)
        );
        // One event from the host.
        let mut e: libc::input_event = std::mem::zeroed();
        let n = libc::read(
            fd,
            (&raw mut e).cast(),
            std::mem::size_of::<libc::input_event>(),
        );
        println!("event {n} {} {} {}", e.type_, e.code, e.value);
        // Rumble: upload, play, erase.
        let mut ff: libc::ff_effect = std::mem::zeroed();
        ff.type_ = 0x50;
        ff.id = -1;
        ff.replay.length = 250;
        ff.u[0] = 0xffff | (0x8000 << 16);
        let r = libc::ioctl(
            fd,
            ioc(1, 0x80, std::mem::size_of::<libc::ff_effect>() as u64) as _,
            &mut ff,
        );
        println!("upload {r} {}", ff.id);
        let mut play: libc::input_event = std::mem::zeroed();
        play.type_ = 0x15;
        play.code = ff.id as u16;
        play.value = 1;
        libc::write(
            fd,
            (&raw const play).cast(),
            std::mem::size_of::<libc::input_event>(),
        );
        println!(
            "erase {}",
            libc::ioctl(fd, ioc(1, 0x81, 4) as _, ff.id as libc::c_int)
        );
        libc::close(fd);
    }
}

const TOKEN: &str = "000102030405060708090a0b0c0d0e0f";

fn run(socket: Option<&str>, file: &str) -> (Vec<String>, Option<Vec<[u8; 24]>>) {
    let dir = std::env::temp_dir().join(format!("padshim-{}-{}", std::process::id(), file.len()));
    std::fs::create_dir_all(&dir).unwrap();
    let node = dir.join("event3");
    std::fs::write(&node, file).unwrap();
    let name = format!("padshim-test-{}-{}", std::process::id(), file.len());
    let listener =
        UnixListener::bind_addr(&SocketAddr::from_abstract_name(name.as_bytes()).unwrap()).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["helper", "--exact", "--nocapture", "--test-threads=1"])
        .env("LD_PRELOAD", shim())
        .env("PADSHIM_DIR", format!("{}/", dir.display()))
        .env("PADSHIM_OPEN", &node)
        .stdout(std::process::Stdio::piped());
    if let Some(s) = socket {
        cmd.env("DROIDC_PAD_SOCKET", if s.is_empty() { &name } else { s });
    }
    let mut child = cmd.spawn().unwrap();
    // The host: take the hello, send one button press, then read what the game sends.
    let mut got = None;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while std::time::Instant::now() < deadline && child.try_wait().unwrap().is_none() {
        if let Ok((mut s, _)) = listener.accept() {
            s.set_nonblocking(false).unwrap();
            let mut records = Vec::new();
            let mut r = [0u8; 24];
            s.read_exact(&mut r).unwrap();
            records.push(r);
            s.write_all(&padshim::desc::record(1, 0x130, 1)).unwrap();
            while s.read_exact(&mut r).is_ok() {
                records.push(r);
            }
            got = Some(records);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let out = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .filter(|l| {
            [
                "stat", "err", "id", "name", "keys", "abs", "fionread", "event", "upload", "erase",
            ]
            .iter()
            .any(|p| l.starts_with(p))
        })
        .collect();
    child.wait().unwrap();
    let _ = std::fs::remove_file(&node);
    let _ = std::fs::remove_dir(&dir);
    (out, got)
}

#[test]
fn a_placeholder_reads_as_a_controller() {
    let (out, got) = run(
        Some(""),
        &format!("selkie-pad 1 7 045e 028e {TOKEN} Xbox Wireless Controller\n"),
    );
    assert_eq!(
        out,
        [
            "stat chr=true major=13 minor=67",
            "id 0 045e 028e",
            "name 25 Xbox Wireless Controller",
            "keys 13",
            "abs -32768 32767",
            "fionread 0",
            "event 24 1 304 1",
            "upload 0 0",
            "erase 0",
        ]
    );
    let got = got.expect("the game connected");
    let tail = |r: &[u8; 24]| {
        (
            u16::from_le_bytes([r[16], r[17]]),
            u16::from_le_bytes([r[18], r[19]]),
            i32::from_le_bytes([r[20], r[21], r[22], r[23]]),
        )
    };
    // Who it is (with the token), the effect, the play (the game's own write), the erase.
    assert_eq!(
        got[0][..16],
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
    );
    assert_eq!(
        got.iter().map(tail).collect::<Vec<_>>(),
        [
            (0x7f00, 1, 7),
            (0x7f01, 0, 0x00fa_80ff),
            (0x15, 0, 1),
            (0x7f02, 0, 0)
        ]
    );
}

#[test]
fn with_no_host_the_open_fails_and_another_file_is_left_alone() {
    let (out, got) = run(
        Some("padshim-test-nobody-listens"),
        &format!("selkie-pad 1 7 045e 028e {TOKEN} Pad\n"),
    );
    assert_eq!(
        out,
        [
            "stat chr=true major=13 minor=67",
            &format!("err {}", libc::ENODEV)
        ]
    );
    assert!(got.is_none());
    // A file that isn't a placeholder opens as itself; the evdev questions then fail as they
    // would on any file.
    let (out, got) = run(Some(""), "something else entirely\n");
    assert!(got.is_none());
    assert_eq!(out[1], "id -1 0000 0000", "{out:?}");
}
