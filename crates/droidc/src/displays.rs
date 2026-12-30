//! Clearing what dead graphical sessions leave behind (#12): Wayland sockets and their locks in
//! `$XDG_RUNTIME_DIR`, X sockets in `/tmp/.X11-unix` with their `/tmp/.X<n>-lock` files, and Mutter's
//! Xwayland auth files.
//!
//! The guest shares Android's PID namespace, so Xwayland's own staleness check (`kill(pid, 0)` on the
//! pid in the lock) can take an unrelated app that reused the pid for a live server, and the next session
//! moves on to `:1`, `:2`, ... Here nothing is judged by pid:
//! - a Wayland socket is stale when `connect` is refused and nobody holds its `.lock` (libwayland keeps
//!   an exclusive `flock` on it for as long as the compositor runs);
//! - an X display is stale when its socket is missing or refuses connections;
//! - the auth files go once no X display is live.
//!
//! Live displays, the host compositor's among them, are never touched.

use rustix::fs::{flock, FlockOperation};
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Connects to the socket at `p` without waiting: a listener whose queue is full would hold the caller up
/// until it accepts, which an X server that never came up doesn't (#342). `AGAIN` is that listener.
fn connect_now(p: &Path) -> rustix::io::Result<UnixStream> {
    use rustix::net::{
        connect, socket_with, AddressFamily, SocketAddrUnix, SocketFlags, SocketType,
    };
    let s = socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )?;
    connect(&s, &SocketAddrUnix::new(p)?)?;
    Ok(s.into())
}

/// Whether something listens on `p`. A missing file, a refused connection or a file that
/// is not a socket all count as dead; any other error (permissions) as live, to be safe.
pub(crate) fn socket_live(p: &Path) -> bool {
    use rustix::io::Errno;
    !matches!(
        connect_now(p),
        Err(Errno::NOTSOCK | Errno::CONNREFUSED | Errno::NOENT)
    )
}

/// Whether the X server on the socket `p` serves clients: it answers a connection's first message within
/// `limit`. That it refuses this one, which brings no authorization, is an answer too.
///
/// A connection by itself proves nothing. The compositor makes the socket and hands it to Xwayland, which
/// takes nobody in until the compositor's X11 side is up, and it never is when that fails (#342). One
/// connection is made for the whole wait, since the queue holds only one or two.
pub(crate) fn x_answers(p: &Path, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    let mut s = loop {
        match connect_now(p) {
            Ok(s) => break s,
            Err(rustix::io::Errno::AGAIN) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(500))
            }
            Err(_) => return false,
        }
    };
    let left = deadline.saturating_duration_since(Instant::now());
    // Little-endian, protocol 11.0, no authorization.
    const HELLO: [u8; 12] = [b'l', 0, 11, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let mut answer = [0u8; 1];
    s.set_nonblocking(false).is_ok()
        && s.set_read_timeout(Some(left.max(Duration::from_millis(1))))
            .is_ok()
        && s.write_all(&HELLO).is_ok()
        && s.read_exact(&mut answer).is_ok()
}

/// Whether some process holds `lock` (an exclusive `flock`). False when it cannot be opened.
fn lock_held(lock: &Path) -> bool {
    let Ok(f) = fs::OpenOptions::new().read(true).open(lock) else {
        return false;
    };
    loop {
        match flock(&f, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return false, // released when `f` drops
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => return true,
        }
    }
}

fn remove(p: &Path, out: &mut Vec<PathBuf>) {
    match fs::remove_file(p) {
        Ok(()) => out.push(p.to_path_buf()),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => eprintln!("warn: could not remove {}: {e}", p.display()),
    }
}

fn names(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// `wayland-N` (not `wayland-N.lock`), the names libwayland's `wl_display_add_socket_auto` picks.
fn wayland_name(n: &str) -> bool {
    n.strip_prefix("wayland-")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// The display number of `X<n>` (a socket) or `.X<n>-lock`.
pub(crate) fn x_display(n: &str) -> Option<u32> {
    n.strip_prefix(".X")
        .and_then(|r| r.strip_suffix("-lock"))
        .or_else(|| n.strip_prefix('X'))
        .and_then(|d| d.parse().ok())
}

/// Removes the stale displays' files under `runtime` (`$XDG_RUNTIME_DIR`) and `tmp` (`/tmp`).
/// Returns what was removed.
pub fn sweep(runtime: &Path, tmp: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();

    // Wayland: a socket and its lock, or a lock alone.
    let rt = names(runtime);
    let mut seen: Vec<&str> = Vec::new();
    for n in &rt {
        let base = n.strip_suffix(".lock").unwrap_or(n);
        if !wayland_name(base) || seen.contains(&base) {
            continue;
        }
        seen.push(base);
        let sock = runtime.join(base);
        let lock = runtime.join(format!("{base}.lock"));
        // Both tests: a compositor that answers is live even if it keeps no lock (or not as libwayland
        // does), and one holding its lock is live even while it is not accepting yet.
        let stale = !(lock.exists() && lock_held(&lock)) && !socket_live(&sock);
        if stale {
            remove(&sock, &mut out);
            remove(&lock, &mut out);
        }
    }

    // X: a display is live only if its socket answers.
    let xdir = tmp.join(".X11-unix");
    let mut displays: Vec<u32> = names(&xdir)
        .iter()
        .chain(names(tmp).iter())
        .filter_map(|n| x_display(n))
        .collect();
    displays.sort_unstable();
    displays.dedup();
    let mut any_live = false;
    for d in displays {
        let sock = xdir.join(format!("X{d}"));
        if socket_live(&sock) {
            any_live = true;
            continue;
        }
        remove(&sock, &mut out);
        remove(&tmp.join(format!(".X{d}-lock")), &mut out);
    }

    // Mutter's per-session Xwayland auth files, useless once no X server runs.
    if !any_live {
        for n in rt.iter().filter(|n| n.starts_with(".mutter-Xwaylandauth.")) {
            remove(&runtime.join(n), &mut out);
        }
    }
    out
}

/// Where X keeps its sockets and locks: `/tmp` (`DROIDC_X11_TMP` replaces it in tests).
pub fn x_tmp() -> PathBuf {
    std::env::var_os("DROIDC_X11_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

/// Makes the directories X and ICE sockets live in under `tmp`, open to everyone like `/tmp`. On a
/// host systemd-tmpfiles does that at boot. Nothing does in the guest, and KWin then starts no
/// Xwayland. Ones that exist are left as they are.
pub fn make_socket_dirs(tmp: &Path) {
    use std::os::unix::fs::PermissionsExt;
    for name in [".X11-unix", ".ICE-unix"] {
        let dir = tmp.join(name);
        let made = match fs::create_dir(&dir) {
            Ok(()) => fs::set_permissions(&dir, fs::Permissions::from_mode(0o1777)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(e),
        };
        if let Err(e) = made {
            eprintln!("warn: could not make {}: {e}", dir.display());
        }
    }
}

/// [`sweep`] with a one-line report of what went.
pub fn sweep_and_report(runtime: &Path) {
    let gone = sweep(runtime, &x_tmp());
    if !gone.is_empty() {
        let list: Vec<String> = gone.iter().map(|p| p.display().to_string()).collect();
        eprintln!(
            "note: removed {} stale display file(s): {}",
            gone.len(),
            list.join(", ")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    fn dead_socket(p: &Path) {
        drop(UnixListener::bind(p).unwrap()); // the file stays, nothing listens
                                              // Tests that spawn processes run alongside: a fork while the listener was open leaves a copy
                                              // of it in the child until the child execs, and connects succeed until then. Wait it out so
                                              // the socket is dead when the test sweeps.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while socket_live(p) {
            assert!(
                std::time::Instant::now() < deadline,
                "{} stayed live",
                p.display()
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn an_x_server_that_serves_nobody_does_not_answer() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("X0");
        let short = Duration::from_millis(300);
        assert!(!x_answers(&p, short), "no socket");

        // A socket nobody accepts on, as Mutter leaves it: connections queue up, then find no room.
        let x = UnixListener::bind(&p).unwrap();
        rustix::net::listen(&x, 1).unwrap();
        for _ in 0..4 {
            assert!(!x_answers(&p, short));
        }
        let started = Instant::now();
        assert!(socket_live(&p), "its listener is there");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "and asking doesn't wait"
        );

        // One that comes up late, and refuses.
        let served = std::thread::spawn(move || {
            std::thread::sleep(short);
            for c in x.incoming() {
                let mut c = c.unwrap();
                let mut hello = [0u8; 12];
                if c.read_exact(&mut hello).is_ok() && c.write_all(&[0]).is_ok() {
                    return hello;
                }
            }
            unreachable!()
        });
        assert!(x_answers(&p, Duration::from_secs(10)));
        assert_eq!(&served.join().unwrap()[..3], &[b'l', 0, 11]);
    }

    #[test]
    fn names_are_recognised() {
        assert!(wayland_name("wayland-0"));
        assert!(wayland_name("wayland-12"));
        assert!(!wayland_name("wayland-"));
        assert!(!wayland_name("wayland-0.lock"));
        assert!(!wayland_name("wayland-x"));
        assert_eq!(x_display("X0"), Some(0));
        assert_eq!(x_display(".X11-lock"), Some(11));
        assert_eq!(x_display(".X11-unix"), None);
        assert_eq!(x_display("Xauthority"), None);
    }

    #[test]
    fn stale_displays_go_and_live_ones_stay() {
        let d = tempfile::tempdir().unwrap();
        let run = d.path().join("run");
        let tmp = d.path().join("tmp");
        fs::create_dir_all(&run).unwrap();
        fs::create_dir_all(tmp.join(".X11-unix")).unwrap();

        // live compositor: socket listening, lock held (as libwayland does)
        let _host = UnixListener::bind(run.join("wayland-0")).unwrap();
        fs::write(run.join("wayland-0.lock"), "").unwrap();
        let held = fs::File::open(run.join("wayland-0.lock")).unwrap();
        flock(&held, FlockOperation::NonBlockingLockExclusive).unwrap();
        // dead session: socket left, lock free
        dead_socket(&run.join("wayland-1"));
        fs::write(run.join("wayland-1.lock"), "").unwrap();
        // a lock without its socket
        fs::write(run.join("wayland-2.lock"), "").unwrap();
        // a dead socket without a lock (Selkie's compositor makes none)
        dead_socket(&run.join("wayland-3"));
        // a live one without a lock
        let _live4 = UnixListener::bind(run.join("wayland-4")).unwrap();
        // not ours
        fs::write(run.join("bus"), "").unwrap();

        // X: :0 dead (pid in the lock is irrelevant), :1 has a lock but no socket
        dead_socket(&tmp.join(".X11-unix/X0"));
        fs::write(tmp.join(".X0-lock"), "     21901\n").unwrap();
        fs::write(tmp.join(".X1-lock"), "     21901\n").unwrap();
        fs::write(run.join(".mutter-Xwaylandauth.03XOY3"), "").unwrap();

        let mut gone = sweep(&run, &tmp);
        gone.sort();
        let mut want = vec![
            run.join("wayland-1"),
            run.join("wayland-1.lock"),
            run.join("wayland-2.lock"),
            run.join("wayland-3"),
            tmp.join(".X11-unix/X0"),
            tmp.join(".X0-lock"),
            tmp.join(".X1-lock"),
            run.join(".mutter-Xwaylandauth.03XOY3"),
        ];
        want.sort();
        assert_eq!(gone, want);
        for keep in ["wayland-0", "wayland-0.lock", "wayland-4", "bus"] {
            assert!(run.join(keep).exists(), "{keep} must stay");
        }
        assert!(sweep(&run, &tmp).is_empty(), "nothing left the second time");
    }

    #[test]
    fn socket_dirs_are_made_for_everyone_and_existing_ones_kept() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let mode = |n: &str| {
            let md = fs::metadata(tmp.path().join(n)).unwrap();
            assert!(md.is_dir());
            md.permissions().mode() & 0o7777
        };
        fs::create_dir(tmp.path().join(".ICE-unix")).unwrap();
        fs::set_permissions(
            tmp.path().join(".ICE-unix"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        make_socket_dirs(tmp.path());
        assert_eq!(mode(".X11-unix"), 0o1777);
        assert_eq!(mode(".ICE-unix"), 0o700);
        make_socket_dirs(tmp.path());
        assert_eq!(mode(".X11-unix"), 0o1777);
    }

    #[test]
    fn auth_files_stay_while_an_x_server_runs() {
        let d = tempfile::tempdir().unwrap();
        let run = d.path().join("run");
        let tmp = d.path().join("tmp");
        fs::create_dir_all(&run).unwrap();
        fs::create_dir_all(tmp.join(".X11-unix")).unwrap();
        let _x = UnixListener::bind(tmp.join(".X11-unix/X0")).unwrap();
        fs::write(tmp.join(".X0-lock"), "1\n").unwrap();
        fs::write(run.join(".mutter-Xwaylandauth.AAAA"), "").unwrap();
        assert!(sweep(&run, &tmp).is_empty());
    }
}
