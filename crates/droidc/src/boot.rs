//! What a booting system does before its services start, and nothing here does for a guest: there is
//! no system manager to run `systemd-tmpfiles-setup.service` or the units a first boot leaves to
//! `/var` (#48, #11).
//!
//! Until the systemd stand-in runs those units from the image itself (rookery, #129), the keeper runs
//! the two steps the rest of the guest depends on, each time it starts, as systemd would on each boot:
//!
//! - [`apply_tmpfiles`]: the image's own `systemd-tmpfiles --create --boot` for `/var`, so `/var/log`,
//!   `/var/lib/flatpak`, `/var/tmp` and the targets of `/opt`, `/srv` and `/mnt` exist.
//! - [`start_flatpak_remotes`]: has Flatpak apply the image's `remotes.d` (Flathub on most images), which
//!   it does whenever it first opens the system installation.
//!
//! Neither can stop the guest from starting: what fails is reported and the keeper goes on.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// The image's `systemd-tmpfiles`.
pub const TMPFILES: &str = "/usr/bin/systemd-tmpfiles";
/// What `systemd-tmpfiles` creates here. The rest of what it would do at boot is `/run`, `/tmp` and
/// `/dev`, which the guest's launcher sets up itself.
pub const TMPFILES_PREFIX: &str = "/var";
/// How long `systemd-tmpfiles` may take before it is stopped. It usually takes well under a second;
/// this only keeps a hung run from holding the guest.
pub const TMPFILES_TIMEOUT: Duration = Duration::from_secs(60);
/// How many lines of `systemd-tmpfiles`' complaints the keeper passes on.
const MAX_REPORTED_LINES: usize = 20;

/// The image's `flatpak`.
pub const FLATPAK: &str = "/usr/bin/flatpak";
/// Where Flatpak reads the remotes an image adds to the system installation (`flatpak(1)`, "FILE
/// FORMATS": `.flatpakrepo` files in `remotes.d`), highest priority first.
pub const REMOTES_DIRS: [&str; 2] = ["/etc/flatpak/remotes.d", "/usr/share/flatpak/remotes.d"];

/// How `systemd-tmpfiles` is run: its command line and, without root, the configuration it reads
/// from standard input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TmpfilesRun {
    pub argv: Vec<String>,
    pub stdin: Option<String>,
}

/// How to apply the image's `tmpfiles.d` to the guest rooted at `root` (`/` in the guest itself) with
/// `bin`, or `None` when the image has no `systemd-tmpfiles`. As root, `systemd-tmpfiles` reads the
/// configuration itself. Otherwise it gets the same configuration with every owner set to the
/// invoking user (`rookery::tmpfiles::merged_config`): the guest has one user, and a line that names
/// `root` or a system group would fail before it sets the mode.
pub fn tmpfiles_run(root: &Path, bin: &Path, as_root: bool) -> Option<TmpfilesRun> {
    if !bin.is_file() {
        return None;
    }
    let mut argv = vec![
        bin.display().to_string(),
        "--create".into(),
        "--boot".into(),
        format!("--prefix={TMPFILES_PREFIX}"),
    ];
    if root != Path::new("/") {
        argv.push(format!("--root={}", root.display()));
    }
    let stdin = if as_root {
        None
    } else {
        argv.push("-".into());
        Some(rookery::tmpfiles::merged_config(root, true))
    };
    Some(TmpfilesRun { argv, stdin })
}

/// What came of a run of `systemd-tmpfiles`.
#[derive(Debug)]
pub struct Outcome {
    /// `None` when it was stopped after the timeout.
    pub status: Option<ExitStatus>,
    /// What it wrote to standard error.
    pub stderr: String,
}

/// Runs `run`, stopping it after `timeout`.
pub fn run(run: &TmpfilesRun, timeout: Duration) -> std::io::Result<Outcome> {
    let mut c = Command::new(&run.argv[0]);
    c.args(&run.argv[1..])
        .stdin(if run.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = c.spawn()?;
    // Both ends on threads of their own: a full pipe on either side would block the other.
    let writer = child.stdin.take().map(|mut pipe| {
        let text = run.stdin.clone().unwrap_or_default();
        std::thread::spawn(move || {
            // It may exit before reading everything; what it read is what it reports on.
            let _ = pipe.write_all(text.as_bytes());
        })
    });
    let reader = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut out = Vec::new();
            let _ = pipe.read_to_end(&mut out);
            String::from_utf8_lossy(&out).into_owned()
        })
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break Some(s);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    if let Some(w) = writer {
        let _ = w.join();
    }
    let stderr = reader.and_then(|r| r.join().ok()).unwrap_or_default();
    Ok(Outcome { status, stderr })
}

/// Applies the image's `tmpfiles.d` to `/var` of the guest the keeper runs in, reporting what went
/// wrong on standard error. A line `systemd-tmpfiles` can't apply (a file system attribute, an ACL)
/// leaves the rest applied.
pub fn apply_tmpfiles() {
    let as_root = rustix::process::geteuid().is_root();
    let Some(plan) = tmpfiles_run(Path::new("/"), Path::new(TMPFILES), as_root) else {
        eprintln!("note: the image has no {TMPFILES}; /var is left as it is");
        return;
    };
    match run(&plan, TMPFILES_TIMEOUT) {
        Ok(out) => report(&out),
        Err(e) => eprintln!("warn: could not run {TMPFILES}: {e}"),
    }
}

fn report(out: &Outcome) {
    match out.status {
        Some(s) if s.success() => return,
        Some(s) => eprintln!("warn: {TMPFILES} could not set up all of {TMPFILES_PREFIX} ({s})"),
        None => eprintln!(
            "warn: {TMPFILES} was stopped after {}s",
            TMPFILES_TIMEOUT.as_secs()
        ),
    }
    let lines: Vec<&str> = out
        .stderr
        .lines()
        .filter(|l| !l.trim().is_empty())
        .collect();
    for l in lines.iter().take(MAX_REPORTED_LINES) {
        eprintln!("  {l}");
    }
    if lines.len() > MAX_REPORTED_LINES {
        eprintln!("  ({} more)", lines.len() - MAX_REPORTED_LINES);
    }
}

/// The `.flatpakrepo` files the image adds under `root`, by guest path.
pub fn image_remotes(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in REMOTES_DIRS {
        let host = root.join(dir.trim_start_matches('/'));
        let Ok(entries) = std::fs::read_dir(&host) else {
            continue;
        };
        let mut found: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.file_name())
            .filter(|n| n.to_string_lossy().ends_with(".flatpakrepo"))
            .map(|n| Path::new(dir).join(n))
            .collect();
        found.sort();
        out.extend(found);
    }
    out
}

/// The command that has Flatpak apply the image's remotes to the system installation, or `None` when
/// there is nothing to apply or nothing to apply it with. Any command that opens the system
/// installation does: Flatpak adds each remote in `remotes.d` it hasn't added before (it keeps the
/// list in the repository's `xa.applied-remotes`, so a remote the user removed stays removed). Without
/// root it asks `flatpak-system-helper` to, on the system bus, so that bus must be there.
pub fn flatpak_remotes_command(
    root: &Path,
    bin: &Path,
    as_root: bool,
    system_bus: bool,
) -> Option<Vec<String>> {
    if !bin.is_file() || image_remotes(root).is_empty() || !(as_root || system_bus) {
        return None;
    }
    Some(vec![
        bin.display().to_string(),
        "remotes".into(),
        "--system".into(),
    ])
}

/// Starts Flatpak applying the image's remotes (see [`flatpak_remotes_command`]) in the guest the
/// keeper runs in. Returns the child, for the keeper to reap; its output goes to the keeper's log.
pub fn start_flatpak_remotes() -> Option<Child> {
    let argv = flatpak_remotes_command(
        Path::new("/"),
        Path::new(FLATPAK),
        rustix::process::geteuid().is_root(),
        std::env::var_os("DBUS_SYSTEM_BUS_ADDRESS").is_some(),
    )?;
    match Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
    {
        Ok(c) => Some(c),
        Err(e) => {
            eprintln!("warn: could not run {FLATPAK}: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn write(root: &Path, rel: &str, text: &str) -> PathBuf {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, text).unwrap();
        p
    }

    fn script(root: &Path, rel: &str, body: &str) -> PathBuf {
        let p = write(root, rel, &format!("#!/bin/sh\n{body}\n"));
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[test]
    fn without_root_the_config_comes_on_stdin_with_owners_stripped() {
        let t = tempfile::tempdir().unwrap();
        let bin = script(t.path(), "usr/bin/systemd-tmpfiles", "exit 0");
        write(
            t.path(),
            "usr/lib/tmpfiles.d/var.conf",
            "d /var/log 0755 root root -\n",
        );
        let plan = tmpfiles_run(t.path(), &bin, false).unwrap();
        assert_eq!(
            plan.argv[1..],
            [
                "--create".to_string(),
                "--boot".into(),
                "--prefix=/var".into(),
                format!("--root={}", t.path().display()),
                "-".into(),
            ]
        );
        assert_eq!(
            plan.stdin.as_deref(),
            Some("# /usr/lib/tmpfiles.d/var.conf\nd /var/log 0755 - - -\n")
        );
        // As root, systemd-tmpfiles reads the image's files itself.
        let plan = tmpfiles_run(t.path(), &bin, true).unwrap();
        assert_eq!(plan.stdin, None);
        assert_ne!(plan.argv.last().map(String::as_str), Some("-"));
        // In the guest itself there is no --root.
        let plan = tmpfiles_run(Path::new("/"), &bin, true).unwrap();
        assert!(!plan.argv.iter().any(|a| a.starts_with("--root")));
    }

    #[test]
    fn no_tmpfiles_no_run() {
        let t = tempfile::tempdir().unwrap();
        assert_eq!(
            tmpfiles_run(t.path(), &t.path().join("usr/bin/systemd-tmpfiles"), false),
            None
        );
    }

    #[test]
    fn run_feeds_stdin_and_collects_stderr() {
        let t = tempfile::tempdir().unwrap();
        let seen = t.path().join("seen");
        let bin = script(
            t.path(),
            "bin/fake",
            &format!("cat > {}; echo 'bad line' >&2; exit 65", seen.display()),
        );
        let plan = TmpfilesRun {
            argv: vec![bin.display().to_string()],
            stdin: Some("d /var/x\n".into()),
        };
        let out = run(&plan, Duration::from_secs(10)).unwrap();
        assert_eq!(out.status.and_then(|s| s.code()), Some(65));
        assert_eq!(out.stderr, "bad line\n");
        assert_eq!(std::fs::read_to_string(&seen).unwrap(), "d /var/x\n");
    }

    #[test]
    fn a_hung_run_is_stopped() {
        let t = tempfile::tempdir().unwrap();
        let bin = script(t.path(), "bin/hang", "exec sleep 30");
        let plan = TmpfilesRun {
            argv: vec![bin.display().to_string()],
            stdin: None,
        };
        let started = Instant::now();
        let out = run(&plan, Duration::from_millis(300)).unwrap();
        assert!(out.status.is_none());
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    /// The real thing, where the host has it (CI's Ubuntu does): the image's configuration builds `/var`
    /// without root.
    #[test]
    fn systemd_tmpfiles_builds_var() {
        let bin = Path::new(TMPFILES);
        if !bin.is_file() {
            eprintln!("skipped: no {TMPFILES}");
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        write(
            root,
            "usr/lib/tmpfiles.d/var.conf",
            "q /var 0755 - - -\nL /var/run - - - - ../run\nd /var/log 0755 - - -\n\
             f /var/log/wtmp 0664 root utmp -\nd /var/tmp 1777 root root 30d\n\
             d /var/lib 0755 - - -\nd /var/opt 0755 - - -\nd /var/srv 0755 - - -\n\
             d /var/mnt 0755 - - -\nd /tmp/outside 0755 - - -\n",
        );
        write(
            root,
            "usr/lib/tmpfiles.d/flatpak.conf",
            "d /var/lib/flatpak 0755 root root -\n",
        );
        // An image's admin override, and a masked file.
        write(
            root,
            "etc/tmpfiles.d/flatpak.conf",
            "d /var/lib/flatpak 0700 - - -\n",
        );
        write(root, "usr/lib/tmpfiles.d/masked.conf", "d /var/masked\n");
        std::os::unix::fs::symlink("/dev/null", root.join("etc/tmpfiles.d/masked.conf")).unwrap();
        let out = run(&tmpfiles_run(root, bin, false).unwrap(), TMPFILES_TIMEOUT).unwrap();
        assert!(
            out.status.is_some_and(|s| s.success()),
            "{:?}: {}",
            out.status,
            out.stderr
        );
        for d in ["var/log", "var/lib", "var/opt", "var/srv", "var/mnt"] {
            assert!(root.join(d).is_dir(), "{d}");
        }
        assert!(root.join("var/log/wtmp").is_file());
        let mode = |p: &str| {
            std::fs::metadata(root.join(p))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        assert_eq!(mode("var/tmp"), 0o1777);
        assert_eq!(mode("var/lib/flatpak"), 0o700);
        assert_eq!(
            std::fs::read_link(root.join("var/run")).unwrap(),
            Path::new("../run")
        );
        assert!(!root.join("var/masked").exists());
        assert!(!root.join("tmp/outside").exists());
    }

    #[test]
    fn flatpak_applies_remotes_only_with_something_to_apply() {
        let t = tempfile::tempdir().unwrap();
        let bin = script(t.path(), "usr/bin/flatpak", "exit 0");
        assert_eq!(flatpak_remotes_command(t.path(), &bin, true, true), None);
        write(
            t.path(),
            "usr/share/flatpak/remotes.d/flathub.flatpakrepo",
            "[Flatpak Repo]\n",
        );
        write(t.path(), "usr/share/flatpak/remotes.d/README", "");
        assert_eq!(
            image_remotes(t.path()),
            [PathBuf::from(
                "/usr/share/flatpak/remotes.d/flathub.flatpakrepo"
            )]
        );
        let cmd = flatpak_remotes_command(t.path(), &bin, false, true).unwrap();
        assert_eq!(cmd[1..], ["remotes", "--system"]);
        assert!(flatpak_remotes_command(t.path(), &bin, true, false).is_some());
        // Without root, only the system helper can write the installation, and it answers on the bus.
        assert_eq!(flatpak_remotes_command(t.path(), &bin, false, false), None);
        // No flatpak, nothing to run.
        assert_eq!(
            flatpak_remotes_command(t.path(), &t.path().join("nope"), true, true),
            None
        );
    }
}
