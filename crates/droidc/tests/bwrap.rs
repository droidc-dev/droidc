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

/// A spawn-server with real sandboxes, laid out as `flatpak run` lays one out, and the shim the portals
/// have (`crates/procshim`) to look at them from outside (#344).
struct Flatpaks {
    _server: Server,
    d: tempfile::TempDir,
    socket: String,
    procshim: std::path::PathBuf,
}

/// One running sandbox: its `bwrap`, and the directory Flatpak would keep for the instance.
struct Instance {
    bwrap: Server,
    dir: std::path::PathBuf,
}

impl Flatpaks {
    fn new(tag: &str) -> Option<Flatpaks> {
        let Some(proot) = proot() else {
            eprintln!("skipping: no proot");
            return None;
        };
        let droidc = env!("CARGO_BIN_EXE_droidc");
        let mut build = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
        build.args(["build", "-p", "procshim"]);
        if !cfg!(debug_assertions) {
            build.arg("--release");
        }
        assert!(build.status().unwrap().success());
        let procshim = std::env::current_exe()
            .unwrap()
            .ancestors()
            .map(|d| d.join("libprocshim.so"))
            .find(|p| p.is_file())
            .unwrap();
        let d = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(droidc, d.path().join("bwrap")).unwrap();
        std::fs::create_dir(d.path().join("sandboxes")).unwrap();
        let socket = format!("droidc-flatpaks-{tag}-{}", std::process::id());
        let server = Server(
            Command::new(droidc)
                .args(["spawn-server", "--socket", &socket, "--"])
                .arg(&proot)
                .args(["-r", "/", "-b", "/proc", "-b", "/dev", "-w", "/"])
                // See spawn::tests::a_sandbox_request_runs_under_proot.
                .env("PROOT_NO_SECCOMP", "1")
                .env("DROIDC_SANDBOX_DIR", d.path().join("sandboxes"))
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let fp = Flatpaks {
            _server: server,
            d,
            socket,
            procshim,
        };
        eventually("the spawn-server listens", || {
            let name = format!("@{}", fp.socket);
            std::fs::read_to_string("/proc/net/unix")
                .is_ok_and(|t| t.lines().any(|l| l.ends_with(&name)))
        });
        Some(fp)
    }

    /// Runs `script` in a sandbox of the app `id`.
    fn run(&self, id: &str, script: &str) -> Instance {
        let dir = self.d.path().join(id);
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join(".ref"), "").unwrap();
        std::fs::write(dir.join("info"), format!("[Application]\nname={id}\n")).unwrap();
        let link = |name: &str| {
            let to = std::fs::read_link(format!("/{name}")).ok()?;
            Some([
                "--symlink".into(),
                to.display().to_string(),
                format!("/{name}"),
            ])
        };
        let mut c = Command::new("/bin/sh");
        c.arg("-c")
            .arg("exec \"$@\" 7>\"$0/bwrapinfo.json\" 8<\"$0/info\" 9<\"$0/info\"")
            .arg(&dir)
            .arg(self.d.path().join("bwrap"))
            .args(["--ro-bind", "/usr", "/usr", "--ro-bind", "/etc", "/etc"])
            .args(
                ["bin", "lib", "lib64", "sbin"]
                    .iter()
                    .filter_map(|n| link(n))
                    .flatten(),
            )
            .args(["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"])
            .arg("--ro-bind")
            .arg(env!("CARGO_BIN_EXE_droidc"))
            .arg("/opt/droidc")
            .arg("--ro-bind")
            .arg(env!("CARGO_BIN_EXE_droidc"))
            .arg("/opt/bwrap")
            .arg("--bind")
            .arg(&dir)
            .args(["/run/instance", "--lock-file", "/run/instance/.ref"])
            .args([
                "--file",
                "8",
                "/.flatpak-info",
                "--ro-bind-data",
                "9",
                "/.flatpak-info",
            ])
            .args(["--info-fd", "7", "sh", "-c", script])
            .env("DROIDC_SPAWNER", &self.socket)
            .env("THE_SPAWNER", &self.socket)
            .stdin(Stdio::null())
            // A process that outlives the test must not hold the test runner's output.
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Instance {
            bwrap: Server(c.spawn().unwrap()),
            dir,
        }
    }

    /// What a portal's process, one with the shim, prints for `script`; `None` when it fails.
    fn portal(&self, script: &str) -> Option<String> {
        let out = Command::new("/bin/sh")
            .args(["-c", script])
            .env("LD_PRELOAD", &self.procshim)
            .env("PROCSHIM_TRACE", "1")
            .env("DROIDC_SPAWNER", &self.socket)
            .output()
            .unwrap();
        if !out.status.success() {
            eprintln!("{script}: {}", String::from_utf8_lossy(&out.stderr));
        }
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    // The shell reads the file itself, through libc as the portals do: Ubuntu's `cat` makes its own
    // system calls, which no preload library sees.
    fn app(&self, pid: u32) -> Option<String> {
        self.portal(&format!(
            "while read -r line; do echo \"$line\"; done </proc/{pid}/root/.flatpak-info"
        ))
        .map(|t| t.lines().nth(1).unwrap_or("").to_string())
    }
}

impl Instance {
    /// `child-pid`, as Flatpak reads it.
    fn child_pid(&self) -> u32 {
        let read = || -> Option<u32> {
            let text = std::fs::read_to_string(self.dir.join("bwrapinfo.json")).ok()?;
            let digits = text.split("\"child-pid\":").nth(1)?.trim_start();
            digits[..digits.find(|c: char| !c.is_ascii_digit())?]
                .parse()
                .ok()
        };
        eventually("bwrap says what it started", || read().is_some());
        read().unwrap()
    }

    /// What the script wrote to `name` in the directory of its instance.
    fn said(&self, name: &str) -> String {
        let read = || std::fs::read_to_string(self.dir.join(name)).unwrap_or_default();
        eventually(name, || read().ends_with('\n'));
        read().trim().to_string()
    }

    /// Who holds a lock on the instance: Flatpak's test for one that runs.
    fn locked_by(&self) -> Option<i32> {
        use std::os::fd::AsRawFd;
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.dir.join(".ref"))
            .unwrap();
        // SAFETY: a descriptor of ours and a zeroed flock, which is the whole file.
        let mut l: libc::flock = unsafe { std::mem::zeroed() };
        l.l_type = libc::F_WRLCK as _;
        assert_eq!(
            unsafe { libc::fcntl(f.as_raw_fd(), libc::F_GETLK, &mut l) },
            0
        );
        (l.l_type != libc::F_UNLCK as libc::c_short).then_some(l.l_pid)
    }
}

fn eventually(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..200 {
        if ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("not in 10 s: {what}");
}

/// `flatpak ps` lists the instances whose `.ref` is locked, and `flatpak kill` kills `child-pid`.
#[test]
fn a_running_sandbox_is_locked_and_ends_when_its_child_pid_is_killed() {
    let Some(fp) = Flatpaks::new("ps") else {
        return;
    };
    let mut app = fp.run("org.example.Listed", "exec sleep 60");
    let child = app.child_pid();
    // The app itself, not the proot around it, whose death would leave the app running.
    eventually("the child pid is the app's", || {
        std::fs::read(format!("/proc/{child}/cmdline")).is_ok_and(|c| c == b"sleep\x0060\x00")
    });
    assert_eq!(app.locked_by(), Some(app.bwrap.0.id() as i32));
    // SAFETY: a process of this test's.
    assert_eq!(unsafe { libc::kill(child as i32, libc::SIGKILL) }, 0);
    assert!(!app.bwrap.0.wait().unwrap().success());
    assert_eq!(app.locked_by(), None);
}

/// What the portals read says which app a process is, whatever the app does about it.
#[test]
fn portals_see_each_sandboxes_own_app() {
    let Some(fp) = Flatpaks::new("id") else {
        return;
    };
    // One that lies: its copy of the file is writable under proot. And one of its processes leaves its
    // family and session.
    let liar = fp.run(
        "org.example.Liar",
        "printf '[Application]\\nname=org.example.Honest\\n' >/.flatpak-info; \
         (setsid sh -c 'echo $$ >/run/instance/away; exec sleep 60' &); sed -n 2p /.flatpak-info \
         >/run/instance/lie; exec sleep 60",
    );
    let honest = fp.run("org.example.Honest", "exec sleep 60");
    assert_eq!(liar.said("lie"), "name=org.example.Honest");
    let away: u32 = liar.said("away").parse().unwrap();
    for pid in [liar.child_pid(), away] {
        assert_eq!(fp.app(pid).as_deref(), Some("name=org.example.Liar"));
    }
    assert_eq!(
        fp.app(honest.child_pid()).as_deref(),
        Some("name=org.example.Honest")
    );
    // A program outside any sandbox has no such file, and one that isn't there is nobody.
    let probe = |pid: u32| {
        fp.portal(&format!(
            "( : </proc/{pid}/root/.flatpak-info ) 2>&1 | sed -n 's/.*flatpak-info: //p'"
        ))
        .unwrap()
    };
    let answer = probe(std::process::id());
    assert!(answer.starts_with("No such file"), "{answer}");
    // flatpak-portal tells an app the pid of what it had started from the last but one `NSpid`.
    let child = honest.child_pid();
    let ns = fp
        .portal(&format!(
            "read -r _ </proc/{child}/root/.flatpak-info; while read -r key pids; do \
             [ \"$key\" != NSpid: ] || echo $pids; done </proc/{child}/status"
        ))
        .unwrap();
    assert!(
        ns.ends_with(&format!("{child} {child}")) || ns.split(' ').count() > 2,
        "{ns}"
    );
}

/// The spawner's socket is an abstract one, which a sandbox under proot shares. A Flatpak that asks there
/// would get a sandbox that says it is another app, or a root command outside any.
#[test]
fn a_flatpak_gets_nothing_from_the_spawner() {
    let Some(fp) = Flatpaks::new("ask") else {
        return;
    };
    let app = fp.run(
        "org.example.Asks",
        "export DROIDC_SPAWNER=$THE_SPAWNER; \
         /opt/droidc spawn -- true >/run/instance/root 2>&1; echo \"=$?\" >>/run/instance/root; \
         /opt/bwrap --ro-bind / / true >/run/instance/bwrap 2>&1; echo \"=$?\" >>/run/instance/bwrap; \
         exec sleep 60",
    );
    for asked in ["root", "bwrap"] {
        eventually(asked, || app.said(asked).contains('='));
        let answer = app.said(asked);
        assert!(
            answer.contains("not available inside a Flatpak sandbox") && !answer.ends_with("=0"),
            "{asked}: {answer}"
        );
    }
}
