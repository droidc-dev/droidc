//! Helpers for tests that start a bus or run something that can reach the developer's own session.
//! Not part of the engine: it is only here so unit tests and `tests/*.rs` share one copy (#318).
//!
//! * [`BusGuard`]: a `dbus-daemon` that is killed and reaped when it goes out of scope, panics
//!   included, and that does not inherit the test runner's file descriptors (a leaked daemon holding
//!   cargo's `build.lock` flock wedges every later build).
//! * [`private_session`] and [`assert_private_runtime`]: anything that can run `systemctl --user` or
//!   talk to the session bus (`droidc host-link` restarts `xdg-desktop-portal.service`) gets its own
//!   `XDG_RUNTIME_DIR` and `DBUS_SESSION_BUS_ADDRESS`, and the test panics instead of touching the real
//!   ones.

#![cfg(unix)]

use std::ffi::OsStr;
use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// A `dbus-daemon` of its own: killed, with everything it started, and reaped on drop.
pub struct BusGuard {
    child: Child,
    /// What `--print-address` said, empty when the daemon was not asked to print one.
    pub address: String,
}

impl BusGuard {
    /// A private session bus at an address of the daemon's choosing, or `None` without `dbus-daemon`.
    pub fn session() -> Option<BusGuard> {
        Self::spawn(["--session", "--nofork", "--print-address"], true)
    }

    /// A private session bus listening on the socket `sock`, or `None` without `dbus-daemon`.
    pub fn session_at(sock: &Path) -> Option<BusGuard> {
        let address = format!("--address=unix:path={}", sock.display());
        Self::spawn(
            [
                "--session",
                "--nofork",
                "--print-address=1",
                address.as_str(),
            ],
            true,
        )
    }

    /// `dbus-daemon` with `args`. With `print_address` the first stdout line becomes [`Self::address`]
    /// (and the daemon must print one). `None` when `dbus-daemon` is not installed; any other failure
    /// panics, since a half-started bus would only make the test fail more obscurely.
    pub fn spawn<I, S>(args: I, print_address: bool) -> Option<BusGuard>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Self::spawn_program("dbus-daemon", args, print_address)
    }

    /// [`Self::spawn`] for a `dbus-daemon` found somewhere other than `PATH`.
    pub fn spawn_program<I, S>(
        program: impl AsRef<OsStr>,
        args: I,
        print_address: bool,
    ) -> Option<BusGuard>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(if print_address {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stderr(Stdio::null())
            // Its own process group, so one kill reaches the services it activates too.
            .process_group(0);
        // SAFETY: only async-signal-safe calls (`syscall`, `fcntl`) between fork and exec.
        unsafe {
            command.pre_exec(|| {
                cloexec_inherited_fds();
                Ok(())
            });
        }
        let mut child = match command.spawn() {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => panic!("cannot start dbus-daemon: {e}"),
        };
        // Guarded before anything below can panic.
        let address = if print_address {
            read_address(&mut child)
        } else {
            String::new()
        };
        let bus = BusGuard { child, address };
        assert!(
            !print_address || !bus.address.is_empty(),
            "dbus-daemon printed no address"
        );
        Some(bus)
    }

    /// The daemon's pid.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for BusGuard {
    fn drop(&mut self) {
        // The daemon is its own group leader (`process_group(0)`), so its pid is the group's.
        // SAFETY: plain syscall on a pid we own.
        unsafe { libc::kill(-(self.child.id() as i32), libc::SIGKILL) };
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A child some production code started (so it is not in its own group): killed and reaped on drop.
pub struct ChildGuard(pub Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Keeps every descriptor above stderr from surviving the `exec`: cargo's build lock and the test
/// harness's pipes must not end up in a daemon that may outlive the run. Marks them close-on-exec
/// rather than closing them, because std reports a failed `exec` through a pipe of its own.
fn cloexec_inherited_fds() {
    // SAFETY: raw syscalls with plain integer arguments.
    unsafe {
        const CLOSE_RANGE_CLOEXEC: libc::c_uint = 4;
        let r = libc::syscall(
            libc::SYS_close_range,
            3 as libc::c_uint,
            libc::c_uint::MAX,
            CLOSE_RANGE_CLOEXEC,
        );
        if r == 0 {
            return;
        }
        // Before Linux 5.11: walk the usual range.
        let mut limit = libc::sysconf(libc::_SC_OPEN_MAX);
        if !(0..=65536).contains(&limit) {
            limit = 4096;
        }
        for fd in 3..limit as libc::c_int {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
    }
}

/// The runtime directories that belong to the developer's real session.
fn real_runtime_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![PathBuf::from(format!(
        "/run/user/{}",
        rustix::process::getuid().as_raw()
    ))];
    // The environment this test run was started in, unless an earlier test already replaced it.
    if let Some(v) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(v));
    }
    dirs
}

/// Panics unless `run` is somewhere other than the developer's real runtime directory (or inside it).
/// A test that can run `systemctl --user` must call this (or [`private_session`]) first.
#[track_caller]
pub fn assert_private_runtime(run: &Path) {
    assert!(
        run.is_absolute(),
        "test isolation: XDG_RUNTIME_DIR must be an absolute path, got {}",
        run.display()
    );
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let run_canon = canon(run);
    for real in real_runtime_dirs() {
        let real_canon = canon(&real);
        assert!(
            !(run.starts_with(&real) || run_canon.starts_with(&real_canon)),
            "test isolation: refusing to run against the real runtime dir {} (got {}); give the \
             test a private XDG_RUNTIME_DIR, or a `systemctl --user` call would reach the \
             developer's own session (#318)",
            real.display(),
            run.display()
        );
    }
}

/// Points `command` at a session of its own: `XDG_RUNTIME_DIR=run` (created, mode 0700, when it does
/// not exist yet) and `DBUS_SESSION_BUS_ADDRESS=bus`, and no way to the real system bus. Panics, rather
/// than carry on, when `run` is the real runtime directory or `bus` is empty or one of the real
/// session's own addresses. Set any other variable after this call; later settings win.
#[track_caller]
pub fn private_session<'a>(command: &'a mut Command, run: &Path, bus: &str) -> &'a mut Command {
    assert_private_runtime(run);
    assert!(
        !bus.is_empty(),
        "test isolation: DBUS_SESSION_BUS_ADDRESS must name a private bus, not be empty"
    );
    // The address the test run started with is the developer's own bus.
    for real in real_runtime_dirs() {
        assert!(
            !bus.contains(real.to_string_lossy().as_ref()),
            "test isolation: {bus} is inside the real runtime dir {}",
            real.display()
        );
    }
    std::fs::create_dir_all(run).unwrap_or_else(|e| panic!("{}: {e}", run.display()));
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(run, std::fs::Permissions::from_mode(0o700));
    command
        .env("XDG_RUNTIME_DIR", run)
        .env("DBUS_SESSION_BUS_ADDRESS", bus)
        // Nothing here may reach the host's system bus either; callers that run a fake one override it.
        .env(
            "DBUS_SYSTEM_BUS_ADDRESS",
            format!("unix:path={}/no-system-bus", run.display()),
        )
        .env_remove("DBUS_STARTER_ADDRESS")
        .env_remove("DBUS_STARTER_BUS_TYPE")
}

/// Reads the first stdout line of a freshly spawned `--print-address` daemon.
fn read_address(child: &mut Child) -> String {
    let mut line = String::new();
    if let Some(out) = child.stdout.take() {
        let _ = BufReader::new(out).read_line(&mut line);
    }
    line.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{catch_unwind, AssertUnwindSafe};

    fn alive(pid: u32) -> bool {
        // SAFETY: signal 0 only checks that the pid exists.
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }

    #[test]
    fn the_daemon_is_gone_after_drop() {
        let Some(bus) = BusGuard::session() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        assert!(!bus.address.is_empty());
        let pid = bus.pid();
        assert!(alive(pid));
        drop(bus);
        assert!(!alive(pid), "dbus-daemon {pid} survived its guard");
    }

    #[test]
    fn the_daemon_is_gone_after_a_panic() {
        let pid = std::cell::Cell::new(0);
        let r = catch_unwind(AssertUnwindSafe(|| {
            let Some(bus) = BusGuard::session() else {
                return;
            };
            pid.set(bus.pid());
            assert!(alive(bus.pid()));
            panic!("the test failed halfway");
        }));
        if pid.get() == 0 {
            eprintln!("skipped: no dbus-daemon");
            return;
        }
        assert!(r.is_err());
        assert!(
            !alive(pid.get()),
            "dbus-daemon {} survived a panic",
            pid.get()
        );
    }

    #[test]
    fn the_daemon_leads_its_own_group_and_inherits_no_extra_fds() {
        // A descriptor without close-on-exec, like cargo's build lock.
        // SAFETY: opens and closes a descriptor of our own.
        let leaked = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
        assert!(leaked > 2);
        let bus = BusGuard::session();
        let Some(bus) = bus else {
            unsafe { libc::close(leaked) };
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let pid = bus.pid();
        // SAFETY: reads a process group id.
        assert_eq!(unsafe { libc::getpgid(pid as i32) }, pid as i32);
        // The daemon's own descriptors may reuse the number; only /dev/null there is our leak.
        let inherited = std::fs::read_link(format!("/proc/{pid}/fd/{leaked}"));
        // SAFETY: closes the descriptor opened above.
        unsafe { libc::close(leaked) };
        assert!(
            !inherited.is_ok_and(|t| t == Path::new("/dev/null")),
            "fd {leaked} leaked into the daemon"
        );
    }

    #[test]
    fn the_real_runtime_dir_is_refused() {
        let real = PathBuf::from(format!("/run/user/{}", rustix::process::getuid().as_raw()));
        assert!(catch_unwind(|| assert_private_runtime(&real)).is_err());
        assert!(catch_unwind(|| assert_private_runtime(&real.join("sub"))).is_err());
        assert!(catch_unwind(|| assert_private_runtime(Path::new("relative"))).is_err());
        let mut c = Command::new("true");
        assert!(catch_unwind(AssertUnwindSafe(|| {
            private_session(&mut c, &real, "unix:path=/x");
        }))
        .is_err());
        let d = tempfile::tempdir().unwrap();
        assert!(catch_unwind(AssertUnwindSafe(|| {
            private_session(&mut c, &d.path().join("run"), "");
        }))
        .is_err());
        assert_private_runtime(d.path());
        private_session(&mut c, &d.path().join("run"), "unix:path=/x");
        let envs: std::collections::HashMap<_, _> = c.get_envs().collect();
        assert_eq!(
            envs[OsStr::new("XDG_RUNTIME_DIR")],
            Some(d.path().join("run").as_os_str())
        );
        assert_eq!(
            envs[OsStr::new("DBUS_SESSION_BUS_ADDRESS")],
            Some(OsStr::new("unix:path=/x"))
        );
    }
}
