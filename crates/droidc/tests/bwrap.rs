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
