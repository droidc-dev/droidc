//! `droidc user-manager`: rookery's manager for the container's user units, where the image's own
//! `systemd --user` doesn't run. It is started by the keeper (`usersvc.rs`) beside the session bus.
//!
//! Today it runs the user's timers: it starts `timers.target`, which brings up every enabled
//! `.timer` unit, and starts their services when they elapse. The rest of the session's services
//! are still started by the supervisor (`supervise.rs`); they move here as rookery learns what they
//! need (`Type=dbus` readiness, `systemd1` on D-Bus).
//!
//! After every step it writes when the next timer elapses to `$XDG_RUNTIME_DIR/droidc/next-timer`
//! (see [`wake_line`]), and removes the file when none will. The host reads it to wake the device
//! for a timer that asked (`WakeSystem=`): nothing in the guest can do that on Android.
//!
//! Units are read once, at start. A timer enabled later is seen when the container's services next
//! start.

use crate::error::{Context, Result};
use rookery::condition::Host;
use rookery::graph::DependencyGraph;
use rookery::job::{JobMode, JobType};
use rookery::paths::{Scope, SearchPath, UserDirs};
use rookery::runner::{Runner, RunnerConfig};
use rookery::specifier::SpecContext;
use rookery::{Loader, UnitName};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Under `$XDG_RUNTIME_DIR/droidc`.
pub const NEXT_TIMER: &str = "next-timer";
const ROOT: &str = "timers.target";
/// The longest the manager sleeps: how soon it notices that the clock was set or the device slept,
/// which the kernel doesn't tell it.
const MAX_WAIT: Duration = Duration::from_secs(1);

/// The line in [`NEXT_TIMER`]: seconds since 1970 at which the next timer elapses, then `wake` if a
/// timer elapsing then set `WakeSystem=`, else `sleep`.
pub fn wake_line(at: SystemTime, wake: bool) -> String {
    let secs = at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    format!("{secs} {}\n", if wake { "wake" } else { "sleep" })
}

/// The manager and where it publishes.
pub struct Manager {
    runner: Runner,
    next: PathBuf,
    published: Option<String>,
}

impl Manager {
    /// A manager for the units on `units`, publishing under `dir` (`$XDG_RUNTIME_DIR/droidc`).
    /// `None` when no timer unit is enabled: there is nothing for it to do.
    pub fn new(units: SearchPath, dir: &Path) -> Result<Option<Manager>> {
        let root = UnitName::parse(ROOT).expect("a valid unit name");
        let graph = DependencyGraph::load(&Loader::new(units), &root, Scope::User);
        let next = dir.join(NEXT_TIMER);
        if !graph
            .units()
            .keys()
            .any(|n| n.to_string().ends_with(".timer"))
        {
            let _ = std::fs::remove_file(&next);
            return Ok(None);
        }
        let config = RunnerConfig {
            scope: Scope::User,
            manager_environment: Vec::new(),
            process_environment: std::env::vars().collect(),
            home: std::env::var_os("HOME").map(PathBuf::from),
            shell: std::env::var("SHELL").ok(),
            notify_socket: None,
            host: Host::default(),
            facts: SpecContext::for_unit(root.clone(), Scope::User),
        };
        let mut runner = Runner::new(graph, config).context("user manager")?;
        if let Err(e) = runner.request(&root, JobType::Start, JobMode::Replace) {
            eprintln!("warn: user manager: {ROOT}: {e:?}");
        }
        Ok(Some(Manager {
            runner,
            next,
            published: None,
        }))
    }

    /// Waits for something to happen, at most [`MAX_WAIT`], handles it, and publishes the next timer.
    pub fn step(&mut self) {
        let now = Instant::now();
        let due = self.runner.executor().next_timer();
        let wait = due.map_or(MAX_WAIT, |(at, _)| {
            at.saturating_duration_since(now).min(MAX_WAIT)
        });
        self.runner.step(wait);
        for line in self.runner.take_log() {
            eprintln!("user manager: {line}");
        }
        for (job, result) in self.runner.take_finished() {
            if !matches!(result, rookery::executor::JobResult::Done) {
                eprintln!("user manager: {job:?}: {result:?}");
            }
        }
        self.publish();
    }

    fn publish(&mut self) {
        let now = Instant::now();
        let line = self.runner.executor().next_timer().map(|(at, wake)| {
            wake_line(SystemTime::now() + at.saturating_duration_since(now), wake)
        });
        if line == self.published {
            return;
        }
        let done = match &line {
            Some(l) => write_whole(&self.next, l),
            None => match std::fs::remove_file(&self.next) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        };
        match done {
            Ok(()) => self.published = line,
            Err(e) => eprintln!("warn: user manager: {}: {e}", self.next.display()),
        }
    }
}

/// A timer as `systemd --user` reports it (`org.freedesktop.systemd1.Timer`): when it next elapses
/// on the wall clock and on the monotonic one, in microseconds, and `WakeSystem=`. systemd writes 0
/// or the largest number for "never".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemdTimer {
    pub realtime: u64,
    pub monotonic: u64,
    pub wake: bool,
}

fn set(usec: u64) -> Option<u64> {
    (usec != 0 && usec != u64::MAX).then_some(usec)
}

/// The earliest elapse among `timers`, as [`Manager`] would publish it: a waking timer before a
/// sleeping one at the same instant. `monotonic_now` is the monotonic clock, in microseconds.
pub fn systemd_next(
    timers: &[SystemdTimer],
    now: SystemTime,
    monotonic_now: u64,
) -> Option<(SystemTime, bool)> {
    timers
        .iter()
        .flat_map(|t| {
            let wall = set(t.realtime).map(|u| UNIX_EPOCH + Duration::from_micros(u));
            let mono = set(t.monotonic)
                .map(|u| now + Duration::from_micros(u.saturating_sub(monotonic_now)));
            [wall, mono].into_iter().flatten().map(|at| (at, t.wake))
        })
        .min_by_key(|&(at, wake)| (at, !wake))
}

const SYSTEMD: &str = "org.freedesktop.systemd1";
/// How often `systemd --user` is asked: it has no signal for "the next timer changed".
const FOLLOW_EVERY: Duration = Duration::from_secs(30);

type UnitRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    zbus::zvariant::OwnedObjectPath,
    u32,
    String,
    zbus::zvariant::OwnedObjectPath,
);

fn systemd_timers(c: &zbus::blocking::Connection) -> zbus::Result<Vec<SystemdTimer>> {
    let units: Vec<UnitRow> = c
        .call_method(
            Some(SYSTEMD),
            "/org/freedesktop/systemd1",
            Some("org.freedesktop.systemd1.Manager"),
            "ListUnitsByPatterns",
            &(vec!["active"], vec!["*.timer"]),
        )?
        .body()
        .deserialize()?;
    let mut timers = Vec::new();
    for unit in units {
        let props: std::collections::HashMap<String, zbus::zvariant::OwnedValue> = c
            .call_method(
                Some(SYSTEMD),
                unit.6.as_str(),
                Some("org.freedesktop.DBus.Properties"),
                "GetAll",
                &("org.freedesktop.systemd1.Timer",),
            )?
            .body()
            .deserialize()?;
        let number = |k: &str| {
            props
                .get(k)
                .and_then(|v| u64::try_from(v).ok())
                .unwrap_or(0)
        };
        timers.push(SystemdTimer {
            realtime: number("NextElapseUSecRealtime"),
            monotonic: number("NextElapseUSecMonotonic"),
            wake: props
                .get("WakeSystem")
                .and_then(|v| bool::try_from(v).ok())
                .unwrap_or(false),
        });
    }
    Ok(timers)
}

fn monotonic_usec() -> u64 {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    (t.tv_sec as u64) * 1_000_000 + (t.tv_nsec as u64) / 1000
}

/// `droidc user-timers`: where the image's `systemd --user` runs the timers itself, asks it every
/// [`FOLLOW_EVERY`] when the next one elapses and publishes that as [`Manager`] does. Ends when the
/// bus does.
pub fn follow_systemd() -> Result<i32> {
    let dir = crate::supervise::runtime_dir()?.join(crate::usersvc::DIR);
    std::fs::create_dir_all(&dir).context(dir.display())?;
    let next = dir.join(NEXT_TIMER);
    let c = zbus::blocking::Connection::session()
        .map_err(|e| crate::error::Error::not_found(format!("session bus: {e}")))?;
    let mut published: Option<String> = None;
    let mut failures = 0;
    loop {
        match systemd_timers(&c) {
            Ok(timers) => {
                failures = 0;
                let line = systemd_next(&timers, SystemTime::now(), monotonic_usec())
                    .map(|(at, wake)| wake_line(at, wake));
                if line != published {
                    let done = match &line {
                        Some(l) => write_whole(&next, l),
                        None => {
                            let _ = std::fs::remove_file(&next);
                            Ok(())
                        }
                    };
                    match done {
                        Ok(()) => published = line,
                        Err(e) => eprintln!("warn: user timers: {}: {e}", next.display()),
                    }
                }
            }
            Err(e) => {
                failures += 1;
                if failures >= 4 {
                    let _ = std::fs::remove_file(&next);
                    eprintln!("warn: user timers: systemd --user stopped answering: {e}");
                    return Ok(1);
                }
            }
        }
        std::thread::sleep(FOLLOW_EVERY);
    }
}

/// Replaces `path` in one step, so a reader never sees half a line.
fn write_whole(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

pub fn run() -> Result<i32> {
    let dir = crate::supervise::runtime_dir()?.join(crate::usersvc::DIR);
    std::fs::create_dir_all(&dir).context(dir.display())?;
    // What its services leave behind comes back to it, not to the keeper.
    crate::supervise::become_subreaper();
    let units = SearchPath::new(Scope::User, &UserDirs::from_env(), None);
    let Some(mut manager) = Manager::new(units, &dir)? else {
        return Ok(0);
    };
    loop {
        manager.step();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wake_line_says_when_and_whether_to_wake() {
        let at = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        assert_eq!(wake_line(at, true), "1800000000 wake\n");
        assert_eq!(wake_line(at, false), "1800000000 sleep\n");
    }

    #[test]
    fn systemd_s_timers_give_the_same_line() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000);
        let t = |realtime, monotonic, wake| SystemdTimer {
            realtime,
            monotonic,
            wake,
        };
        assert_eq!(systemd_next(&[], now, 0), None);
        // Never, both ways systemd writes it.
        assert_eq!(systemd_next(&[t(0, u64::MAX, true)], now, 0), None);
        // A monotonic timer 30 s from now beats a calendar one at 2000 s.
        let timers = [t(2_000_000_000, 0, true), t(0, 90_000_000, false)];
        assert_eq!(
            systemd_next(&timers, now, 60_000_000),
            Some((now + Duration::from_secs(30), false))
        );
        // At the same instant, the one that wakes is the one reported.
        let both = [t(2_000_000_000, 0, false), t(2_000_000_000, 0, true)];
        assert_eq!(
            systemd_next(&both, now, 0),
            Some((UNIX_EPOCH + Duration::from_secs(2_000), true))
        );
    }

    #[test]
    fn no_timers_means_no_manager_and_no_file() {
        let d = tempfile::tempdir().unwrap();
        let units = d.path().join("units");
        std::fs::create_dir_all(&units).unwrap();
        std::fs::write(d.path().join(NEXT_TIMER), "1 sleep\n").unwrap();
        assert!(Manager::new(SearchPath::from_dirs([&units]), d.path())
            .unwrap()
            .is_none());
        assert!(!d.path().join(NEXT_TIMER).exists());
    }

    #[test]
    fn enabled_timers_run_and_the_next_one_is_published() {
        let d = tempfile::tempdir().unwrap();
        let units = d.path().join("units");
        std::fs::create_dir_all(units.join("timers.target.wants")).unwrap();
        let out = d.path().join("ran");
        std::fs::write(
            units.join("timers.target"),
            "[Unit]\nDefaultDependencies=no\n",
        )
        .unwrap();
        std::fs::write(
            units.join("soon.timer"),
            "[Unit]\nDefaultDependencies=no\n[Timer]\nOnActiveSec=200ms\n",
        )
        .unwrap();
        std::fs::write(
            units.join("soon.service"),
            format!(
                "[Unit]\nDefaultDependencies=no\n[Service]\nType=oneshot\nExecStart=/bin/sh -c 'echo x >> {}'\n",
                out.display()
            ),
        )
        .unwrap();
        // Far off, and asking to wake the device for it.
        std::fs::write(
            units.join("yearly.timer"),
            "[Unit]\nDefaultDependencies=no\n[Timer]\nOnCalendar=2099-01-01 00:00:00 UTC\nWakeSystem=yes\nUnit=soon.service\n",
        )
        .unwrap();
        // Not enabled: nothing wants it.
        std::fs::write(
            units.join("never.timer"),
            "[Unit]\nDefaultDependencies=no\n[Timer]\nOnActiveSec=1ms\nUnit=soon.service\n",
        )
        .unwrap();
        for t in ["soon.timer", "yearly.timer"] {
            std::os::unix::fs::symlink(units.join(t), units.join("timers.target.wants").join(t))
                .unwrap();
        }
        let mut m = Manager::new(SearchPath::from_dirs([&units]), d.path())
            .unwrap()
            .expect("two timers are enabled");
        let deadline = Instant::now() + Duration::from_secs(8);
        let ran = || std::fs::read_to_string(&out).map_or(0, |s| s.lines().count());
        while ran() == 0 {
            assert!(
                Instant::now() < deadline,
                "the timer never started its service"
            );
            m.step();
        }
        for _ in 0..3 {
            m.step();
        }
        assert_eq!(ran(), 1);
        // What is left is the one in 2099.
        let line = std::fs::read_to_string(d.path().join(NEXT_TIMER)).unwrap();
        assert_eq!(line, "4070908800 wake\n");
    }
}
