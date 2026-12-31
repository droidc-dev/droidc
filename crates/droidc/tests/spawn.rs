//! Root commands keep the server's socket and trusted ifshim, even through nested sudo.
use std::process::{Command, Stdio};

struct Server(std::process::Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Re-executed under proot, with Android's netlink denial applied after the loader has run.
#[test]
fn root_interfaces() {
    let Ok(mode) = std::env::var("DROIDC_ROOT_NETLINK_TEST") else {
        return;
    };
    match mode.as_str() {
        "shim" => {
            assert_eq!(rustix::process::geteuid().as_raw(), 0);
            assert_eq!(
                std::env::var("LD_PRELOAD").unwrap(),
                "/usr/lib/droidc/ifshim.so"
            );
            assert!(!std::env::var("DROIDC_SPAWNER").unwrap().is_empty());
        }
        _ => assert!(std::env::var_os("LD_PRELOAD").is_none()),
    }
    if mode == "file" {
        let path = std::ffi::CString::new(std::env::var("TEST_USB_NODE").unwrap()).unwrap();
        // SAFETY: path is a valid NUL-terminated string; no fd is returned on failure.
        unsafe {
            assert_eq!(libc::open(path.as_ptr(), libc::O_RDONLY), -1);
        }
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ENODEV)
        );
    }
    let f = |code, jt, jf, k| libc::sock_filter { code, jt, jf, k };
    let mut filter = [
        f(0x20, 0, 0, 0),
        f(0x15, 0, 3, libc::SYS_socket as u32),
        f(0x20, 0, 0, 16),
        f(0x15, 0, 1, libc::AF_NETLINK as u32),
        f(0x06, 0, 0, libc::SECCOMP_RET_ERRNO | libc::EACCES as u32),
        f(0x06, 0, 0, libc::SECCOMP_RET_ALLOW),
    ];
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: the filter outlives prctl; libc owns the returned lists until freed below.
    unsafe {
        assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
        assert_eq!(
            libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program),
            0
        );
        let mut interfaces = std::ptr::null_mut();
        let result = libc::getifaddrs(&mut interfaces);
        let names = libc::if_nameindex();
        if mode != "shim" && mode != "file" {
            assert_eq!(result, -1);
            assert!(names.is_null());
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EACCES)
            );
        } else {
            assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
            assert!(!interfaces.is_null());
            assert!(!names.is_null());
            assert!((*names).if_index > 0);
            libc::freeifaddrs(interfaces);
            libc::if_freenameindex(names);
        }
    }
}

#[test]
fn guest_preload_file_survives_clean_environment() {
    let Some(proot) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join("proot"))
        .find(|p| p.is_file())
    else {
        eprintln!("skipping: no proot");
        return;
    };
    let exe = std::env::current_exe().unwrap();
    let mut build = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    build.args(["build", "-p", "ifshim", "-p", "usbshim"]);
    if !cfg!(debug_assertions) {
        build.arg("--release");
    }
    assert!(build.status().unwrap().success());
    let library = |name: &str| {
        exe.ancestors()
            .map(|d| d.join(name))
            .find(|p| p.is_file())
            .unwrap()
    };
    let dir = tempfile::tempdir().unwrap();
    let preload = dir.path().join("ld.so.preload");
    std::fs::write(
        &preload,
        "/usr/lib/droidc/ifshim.so\n/usr/lib/droidc/usbshim.so\n",
    )
    .unwrap();
    let usbfs = dir.path().join("usb");
    std::fs::create_dir_all(usbfs.join("001")).unwrap();
    let node = usbfs.join("001/002");
    std::fs::write(&node, "").unwrap();
    let out = Command::new(&proot)
        .args(["-r", "/", "-b"])
        .arg(format!("{}:/etc/ld.so.preload", preload.display()))
        .arg("-b")
        .arg(format!(
            "{}:/usr/lib/droidc/ifshim.so",
            library("libifshim.so").display()
        ))
        .arg("-b")
        .arg(format!(
            "{}:/usr/lib/droidc/usbshim.so",
            library("libusbshim.so").display()
        ))
        .args(["/usr/bin/env", "-i", "DROIDC_ROOT_NETLINK_TEST=file"])
        .arg(format!("USBSHIM_USBFS={}", usbfs.display()))
        .arg(format!("TEST_USB_NODE={}", node.display()))
        .arg(format!(
            "DROIDC_USB_SOCKET=droidc-test-{}",
            std::process::id()
        ))
        .arg(&exe)
        .args(["--exact", "root_interfaces", "--nocapture"])
        .env_remove("LD_PRELOAD")
        .env("PROOT_NO_SECCOMP", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(
        out.stderr.is_empty(),
        "host or guest loader errors: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn nested_root_commands_keep_ifshim_when_netlink_is_denied() {
    let Some(proot) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join("proot"))
        .find(|p| p.is_file())
    else {
        eprintln!("skipping: no proot");
        return;
    };
    let exe = std::env::current_exe().unwrap();
    let denied = Command::new(&exe)
        .args(["--exact", "root_interfaces", "--nocapture"])
        .env_remove("LD_PRELOAD")
        .env("DROIDC_ROOT_NETLINK_TEST", "denied")
        .output()
        .unwrap();
    assert!(denied.status.success(), "{denied:?}");
    // As in ifshim's preload tests, cargo test does not itself build the cdylib.
    let mut build = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    build.args(["build", "-p", "ifshim"]);
    if !cfg!(debug_assertions) {
        build.arg("--release");
    }
    assert!(build.status().unwrap().success());
    let ifshim = exe
        .ancestors()
        .map(|d| d.join("libifshim.so"))
        .find(|p| p.is_file())
        .unwrap();
    let droidc = env!("CARGO_BIN_EXE_droidc");
    let dir = tempfile::tempdir().unwrap();
    let sudo = dir.path().join("sudo");
    std::os::unix::fs::symlink(droidc, &sudo).unwrap();
    let socket = format!("droidc-root-ifshim-{}", std::process::id());
    let _server = Server(
        Command::new(droidc)
            .args(["spawn-server", "--socket", &socket, "--"])
            .arg(proot)
            .args(["-0", "-r", "/", "-b", "/proc", "-b", "/dev", "-b"])
            .arg(format!("{droidc}:/usr/bin/droidc"))
            .arg("-b")
            .arg(format!("{droidc}:/usr/bin/sudo"))
            .arg("-b")
            .arg(format!("{}:/usr/lib/droidc/ifshim.so", ifshim.display()))
            .env("PROOT_NO_SECCOMP", "1")
            .env_remove("LD_PRELOAD")
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let run = |mode: &str| {
        let mut command = Command::new("timeout");
        command.args(["-k", "2", "20"]).arg(&sudo);
        if mode == "off" {
            command.env("DROIDC_IFSHIM", "");
        } else {
            command.env_remove("DROIDC_IFSHIM");
        }
        command
            .arg("/usr/bin/sudo")
            .arg(&exe)
            .args(["--exact", "root_interfaces", "--nocapture"])
            .env("DROIDC_SPAWNER", &socket)
            .env("DROIDC_ROOT_NETLINK_TEST", mode)
            .env_remove("LD_PRELOAD")
            .output()
            .unwrap()
    };
    let mut out = run("shim");
    for _ in 0..50 {
        if out.status.success() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        out = run("shim");
    }
    assert!(out.status.success(), "{out:?}");
    let off = run("off");
    assert!(off.status.success(), "{off:?}");
}

/// `sudo -n` end to end (#333): the shim ends at once with sudo's own words and status 1, and the host
/// is asked nothing; once the host allowed everything, the command runs.
#[test]
fn sudo_n_never_asks_the_host() {
    use std::io::{BufRead, BufReader, Write};
    let droidc = env!("CARGO_BIN_EXE_droidc");
    let dir = tempfile::tempdir().unwrap();
    let sudo = dir.path().join("sudo");
    std::os::unix::fs::symlink(droidc, &sudo).unwrap();
    let socket = format!("droidc-sudo-n-{}", std::process::id());
    let mut server = Server(
        Command::new(droidc)
            .args(["spawn-server", "--socket", &socket, "--"])
            // Stands in for the launcher: runs what follows `-w DIR`.
            .args(["/bin/sh", "-c", "shift 2; exec \"$@\"", "sh"])
            .env("DROIDC_SPAWNER_ASK", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut answers = server.0.stdin.take().unwrap();
    let mut questions = BufReader::new(server.0.stdout.take().unwrap()).lines();
    let run = |args: &[&str]| {
        let out = Command::new("timeout")
            .args(["-k", "2", "20"])
            .arg(&sudo)
            .args(args)
            .env("DROIDC_SPAWNER", &socket)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        )
    };
    let refused = (Some(1), "sudo: a password is required".to_string());
    let mut first = run(&["-n", "true"]);
    for _ in 0..50 {
        if first == refused {
            break;
        }
        // The server may not have bound its socket yet.
        std::thread::sleep(std::time::Duration::from_millis(100));
        first = run(&["-n", "true"]);
    }
    assert_eq!(first, refused);
    assert_eq!(run(&["-nE", "true"]), refused);
    assert_eq!(run(&["-nv"]), refused);

    // The first thing the host hears of is a plain `sudo`.
    std::thread::scope(|s| {
        let asked = s.spawn(|| run(&["sh", "-c", "exit 7"]));
        let question = questions.next().unwrap().unwrap();
        assert!(question.starts_with(r#"{"ask":{"id":1,"#), "{question}");
        assert!(question.contains("exit 7"), "{question}");
        writeln!(
            answers,
            r#"{{"answer":{{"id":1,"allow":true,"remember":true}}}}"#
        )
        .unwrap();
        assert_eq!(asked.join().unwrap().0, Some(7));
    });
    assert_eq!(run(&["-n", "sh", "-c", "exit 6"]), (Some(6), String::new()));
    assert_eq!(run(&["-nv"]), (Some(0), String::new()));
}
