//! The guest's `bwrap` end to end, where proot is installed: the shim (droidc as `bwrap`), the host
//! spawn-server and a sandbox proot, with arguments through `--args` as Flatpak passes them.
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Duration;

fn proot() -> Option<std::path::PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join("proot"))
        .find(|p| p.is_file())
}

struct Server(std::process::Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `--args` with an empty `--setenv` value (#86), and a caller whose loader variables would break a
/// host program (#46): its `LD_LIBRARY_PATH` holds a broken `libtalloc.so.2`, which proot links to.
/// The command must still start, see the variables, and see the empty value as empty.
#[test]
fn flatpak_style_arguments_and_the_callers_loader_variables() {
    let Some(proot) = proot() else {
        eprintln!("skipping: no proot");
        return;
    };
    let droidc = env!("CARGO_BIN_EXE_droidc");
    let d = tempfile::tempdir().unwrap();
    let bin = d.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let shim = bin.join("bwrap");
    std::os::unix::fs::symlink(droidc, &shim).unwrap();
    let broken = d.path().join("broken-libs");
    std::fs::create_dir(&broken).unwrap();
    std::fs::write(broken.join("libtalloc.so.2"), b"not a library").unwrap();
    let sandboxes = d.path().join("sandboxes");
    std::fs::create_dir(&sandboxes).unwrap();
    let socket = format!("droidc-bwrap-e2e-{}", std::process::id());
    let _server = Server(
        Command::new(droidc)
            .args(["spawn-server", "--socket", &socket, "--"])
            .arg(&proot)
            .args(["-r", "/", "-b", "/proc", "-b", "/dev", "-b"])
            .arg(format!("{droidc}:/usr/bin/droidc"))
            .args(["-w", "/"])
            // See spawn::tests::a_sandbox_request_runs_under_proot.
            .env("PROOT_NO_SECCOMP", "1")
            .env("DROIDC_SANDBOX_DIR", &sandboxes)
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut args = tempfile::NamedTempFile::new().unwrap();
    args.write_all(b"--ro-bind\0/\0/\0--setenv\0FOO\0\0--setenv\0BAR\0x\0")
        .unwrap();
    let run = || {
        Command::new("/bin/sh")
            .arg("-c")
            // fd 9 for --args; only bwrap gets the loader variable.
            .arg(
                "exec env LD_LIBRARY_PATH=\"$3\" \"$1\" --args 9 /bin/sh -c \
                 'echo \"FOO=[$FOO] BAR=[$BAR] LD=[$LD_LIBRARY_PATH]\"' 9<\"$2\"",
            )
            .arg("sh")
            .arg(&shim)
            .arg(args.path())
            .arg(&broken)
            .env("DROIDC_SPAWNER", &socket)
            .output()
            .unwrap()
    };
    let mut out = run();
    for _ in 0..50 {
        if out.status.success() {
            break;
        }
        // The server may not have bound its socket yet.
        std::thread::sleep(Duration::from_millis(100));
        out = run();
    }
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(out.status.success(), "{stdout}\n{stderr}");
    assert_eq!(
        stdout.trim(),
        format!("FOO=[] BAR=[x] LD=[{}]", broken.display()),
        "{stderr}"
    );
    assert_eq!(std::fs::read_dir(&sandboxes).unwrap().count(), 0);
}

/// A spawner that answers nothing: it accepts the shim's request and tells the test, then reports
/// whether the shim's connection closed within `wait` (the shim exiting, or dying, closes it).
fn closes_within(caller: &str, wait: Duration, ops: &[&str]) -> bool {
    use std::io::Read;
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixListener};
    let droidc = env!("CARGO_BIN_EXE_droidc");
    let d = tempfile::tempdir().unwrap();
    let shim = d.path().join("bwrap");
    std::os::unix::fs::symlink(droidc, &shim).unwrap();
    let name = format!("droidc-bwrap-pdeathsig-{}-{caller}", std::process::id());
    let listener =
        UnixListener::bind_addr(&SocketAddr::from_abstract_name(&name).unwrap()).unwrap();
    // The caller stays alive (`wait`) until the test kills it; the shim is its child.
    let mut parent = Command::new("/bin/sh")
        .arg("-c")
        .arg("\"$@\" & wait")
        .arg("sh")
        .arg(&shim)
        .args(ops)
        .args(["--ro-bind", "/", "/", "sleep", "300"])
        .env("DROIDC_SPAWNER", &name)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let (mut stream, _) = listener.accept().unwrap();
    // The request is one line (with descriptors attached, which a plain read drops).
    let mut request = Vec::new();
    let mut byte = [0u8; 1];
    while !request.ends_with(b"\n") {
        assert_eq!(stream.read(&mut byte).unwrap(), 1, "no request");
        request.push(byte[0]);
    }
    // The shim is waiting for the sandbox. Kill its caller, as a crashing app would be.
    parent.kill().unwrap();
    parent.wait().unwrap();
    stream.set_read_timeout(Some(wait)).unwrap();
    let closed = matches!(stream.read(&mut byte), Ok(0));
    drop(stream); // a shim that is still there goes now (the spawner closed the connection)
    closed
}

/// `--die-with-parent` (#347): glycin starts every image loader under `bwrap --die-with-parent` and
/// relies on it to clean up. The shim must die with its caller, so that the spawner (which kills the
/// sandbox when the shim's connection closes) never leaves the sandbox behind.
#[test]
fn the_shim_dies_with_its_caller_under_die_with_parent() {
    assert!(
        closes_within("die", Duration::from_secs(10), &["--die-with-parent"]),
        "the shim outlived its caller"
    );
}

/// Without the flag bubblewrap leaves the sandbox running, and so does the shim: a control for the
/// test above (it would also pass if the shim always died with its caller).
#[test]
fn the_shim_outlives_its_caller_without_die_with_parent() {
    assert!(
        !closes_within("keep", Duration::from_millis(1500), &["--unshare-all"]),
        "the shim died with its caller without --die-with-parent"
    );
}
