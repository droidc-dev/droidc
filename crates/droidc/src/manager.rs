//! `droidc user-manager`: rookery's manager for the container's user units, where the image's own
//! `systemd --user` doesn't run. It is started by the keeper (`usersvc.rs`) beside the session bus.
//!
//! It runs the user's timers: it starts `timers.target`, which brings up every enabled `.timer`
//! unit, and starts their services when they elapse. And it answers as `org.freedesktop.systemd1`
//! (see [`crate::systemd1`]), on the session bus and on the socket `systemctl --user` connects to,
//! so a unit can be started, stopped and looked at by name; a unit is read when it is first asked
//! for. A `Type=dbus` service counts as started once its `BusName=` has an owner on the session
//! bus, which the manager asks the bus about while one is starting.
//!
//! The session's own services (the desktop, sound, portals) are still started by the supervisor
//! (`supervise.rs`) and by bus activation: nothing starts `default.target` here.
//!
//! After every step it writes when the next timer elapses to `$XDG_RUNTIME_DIR/droidc/next-timer`
//! (see [`wake_line`]), and removes the file when none will. The host reads it to wake the device
//! for a timer that asked (`WakeSystem=`): nothing in the guest can do that on Android.
//!
//! The timers are read once, at start: one enabled later is seen when the container's services
//! next start, or when it is started by name.

use crate::error::{Context, Result};
use crate::systemd1::{Front, Request, UnitError, UnitView};
use rookery::condition::Host;
use rookery::graph::DependencyGraph;
use rookery::job::{JobMode, JobType};
use rookery::lifecycle::{ActiveState, SubState};
use rookery::paths::{Scope, SearchPath, UserDirs};
use rookery::runner::{Runner, RunnerConfig};
use rookery::service::ServiceType;
use rookery::specifier::SpecContext;
use rookery::LoadState;
use rookery::{Loader, UnitName};
use std::collections::HashMap;
use std::io::Read as _;
use std::os::fd::AsFd as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Under `$XDG_RUNTIME_DIR/droidc`.
pub const NEXT_TIMER: &str = "next-timer";
const ROOT: &str = "timers.target";
/// The longest the manager sleeps: how soon it notices that the clock was set or the device slept,
/// which the kernel doesn't tell it.
const MAX_WAIT: Duration = Duration::from_secs(1);
/// How long it sleeps when no timer is waiting: a request on the bus wakes it.
const IDLE_WAIT: Duration = Duration::from_secs(60);
/// How often the bus is asked who owns a starting service's `BusName=`.
const NAME_CHECK: Duration = Duration::from_millis(250);
/// How long after a method answered its job's signals wait, so the caller has the job's path
/// before `JobRemoved` names it.
const SETTLE: Duration = Duration::from_millis(50);
/// Ids for requests that needed no job (the unit was already there): above any the runner gives.
const NO_JOB: u32 = 1 << 30;

/// The line in [`NEXT_TIMER`]: seconds since 1970 at which the next timer elapses, then `wake` if a
/// timer elapsing then set `WakeSystem=`, else `sleep`.
pub fn wake_line(at: SystemTime, wake: bool) -> String {
    let secs = at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    format!("{secs} {}\n", if wake { "wake" } else { "sleep" })
}

/// The manager and where it publishes.
pub struct Manager {
    runner: Runner,
    units: SearchPath,
    next: PathBuf,
    published: Option<String>,
    has_timers: bool,
    bus: Option<Bus>,
}

/// The manager's end of [`crate::systemd1`].
struct Bus {
    front: Arc<Front>,
    requests: std::sync::mpsc::Receiver<Request>,
    woken: std::os::unix::net::UnixStream,
    /// The session bus, to ask who owns a `BusName=`.
    session: Option<zbus::blocking::Connection>,
    /// Jobs a method started, by id: when the method was answered.
    answered: HashMap<u32, Instant>,
    /// `JobNew` and `JobRemoved` (with a result) to send, each not before its time.
    signals: Vec<(Instant, u32, String, Option<&'static str>)>,
    next_no_job: u32,
}

/// The socket services notify the manager on (`$NOTIFY_SOCKET`), in the manager's directory.
const NOTIFY: &str = "notify";

/// The line of a `passwd(5)` or `group(5)` file whose third field is `id`, split at its colons.
fn id_line(file: &str, id: u32) -> Option<Vec<String>> {
    let id = id.to_string();
    std::fs::read_to_string(file).ok()?.lines().find_map(|l| {
        let fields: Vec<&str> = l.split(':').collect();
        (fields.get(2) == Some(&id.as_str()))
            .then(|| fields.into_iter().map(String::from).collect())
    })
}

/// A value of `os-release(5)`, without its quotes.
fn os_value(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let v = l.trim().strip_prefix(key)?.strip_prefix('=')?;
        let v = v.trim_matches(|c| c == '"' || c == '\'');
        (!v.is_empty()).then(|| v.to_string())
    })
}

/// What specifiers expand to for the guest's user: `%t` and `%h` in a unit's paths, and the rest
/// of `systemd.unit(5)`'s table. A fact the guest doesn't have stays unset, and only a unit that
/// asks for it fails.
fn facts(root: UnitName) -> SpecContext {
    let dir = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let line = |p: &str| {
        std::fs::read_to_string(p)
            .ok()
            .map(|s| s.trim().replace('-', ""))
            .filter(|s| !s.is_empty())
    };
    let uid = rustix::process::getuid().as_raw();
    let gid = rustix::process::getgid().as_raw();
    let user = id_line("/etc/passwd", uid);
    let field = |n: usize| {
        user.as_ref()
            .and_then(|u| u.get(n).cloned())
            .filter(|v| !v.is_empty())
    };
    let uname = rustix::system::uname();
    let text =
        |c: &std::ffi::CStr| Some(c.to_string_lossy().into_owned()).filter(|s| !s.is_empty());
    let os = std::fs::read_to_string("/etc/os-release")
        .or_else(|_| std::fs::read_to_string("/usr/lib/os-release"))
        .unwrap_or_default();
    let mut f = SpecContext::for_unit(root, Scope::User);
    f.uid = Some(uid);
    f.gid = Some(gid);
    f.user_name = std::env::var("USER")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| field(0));
    f.group_name = id_line("/etc/group", gid).and_then(|g| g.first().cloned());
    f.home = dir("HOME").or_else(|| field(5).map(PathBuf::from));
    f.shell = std::env::var("SHELL")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| field(6));
    f.xdg_runtime_dir = crate::supervise::runtime_dir().ok();
    f.xdg_state_home = dir("XDG_STATE_HOME");
    f.xdg_cache_home = dir("XDG_CACHE_HOME");
    f.xdg_config_home = dir("XDG_CONFIG_HOME");
    f.hostname = text(uname.nodename());
    f.machine_id = line("/etc/machine-id");
    f.boot_id = line("/proc/sys/kernel/random/boot_id");
    f.kernel_release = text(uname.release());
    // systemd's names for the two architectures droidc runs on.
    f.architecture = text(uname.machine()).map(|m| match m.as_str() {
        "x86_64" => "x86-64".to_string(),
        "aarch64" => "arm64".to_string(),
        _ => m,
    });
    f.os_id = os_value(&os, "ID");
    f.os_version_id = os_value(&os, "VERSION_ID");
    f.os_build_id = os_value(&os, "BUILD_ID");
    f.os_image_id = os_value(&os, "IMAGE_ID");
    f.os_image_version = os_value(&os, "IMAGE_VERSION");
    f
}

fn sub_state(name: &str, active: ActiveState) -> &'static str {
    match active {
        ActiveState::Failed => "failed",
        ActiveState::Active if name.ends_with(".timer") => "waiting",
        ActiveState::Active => "active",
        _ => "dead",
    }
}

fn load_error(name: &UnitName, state: &LoadState) -> std::result::Result<(), UnitError> {
    match state {
        LoadState::Loaded => Ok(()),
        LoadState::NotFound => Err(UnitError::NoSuchUnit(format!("Unit {name} not found."))),
        LoadState::Masked => Err(UnitError::LoadFailed(format!("Unit {name} is masked."))),
        LoadState::Error(e) => Err(UnitError::LoadFailed(format!("Unit {name}: {e}"))),
    }
}

impl Manager {
    /// A manager for the units on `units`, publishing under `dir` (`$XDG_RUNTIME_DIR/droidc`).
    /// With no timer unit enabled ([`Manager::has_timers`]) it has nothing to do until it is
    /// served on a bus ([`Manager::serve`]).
    pub fn new(units: SearchPath, dir: &Path) -> Result<Manager> {
        let root = UnitName::parse(ROOT).expect("a valid unit name");
        let graph = DependencyGraph::load(&Loader::new(units.clone()), &root, Scope::User);
        let next = dir.join(NEXT_TIMER);
        let has_timers = graph
            .units()
            .keys()
            .any(|n| n.to_string().ends_with(".timer"));
        if !has_timers {
            let _ = std::fs::remove_file(&next);
        }
        let config = RunnerConfig {
            scope: Scope::User,
            manager_environment: Vec::new(),
            process_environment: std::env::vars().collect(),
            home: std::env::var_os("HOME").map(PathBuf::from),
            shell: std::env::var("SHELL").ok(),
            notify_socket: Some(dir.join(NOTIFY)),
            host: Host::default(),
            facts: facts(root.clone()),
        };
        let mut runner = Runner::new(graph, config).context("user manager")?;
        if has_timers {
            if let Err(e) = runner.request(&root, JobType::Start, JobMode::Replace) {
                eprintln!("warn: user manager: {ROOT}: {e:?}");
            }
        }
        Ok(Manager {
            runner,
            units,
            next,
            published: None,
            has_timers,
            bus: None,
        })
    }

    /// A timer unit was enabled when the manager started.
    #[must_use]
    pub fn has_timers(&self) -> bool {
        self.has_timers
    }

    /// Answers as `org.freedesktop.systemd1`: under the name on `session`, and on the socket at
    /// `private`. Whether either took; a manager that already answers there is left to it. The
    /// session bus is also where a `Type=dbus` service's name is looked for.
    pub fn serve(
        &mut self,
        session: Option<zbus::blocking::Connection>,
        private: Option<&Path>,
    ) -> bool {
        let (front, requests, woken) = match crate::systemd1::front() {
            Ok(f) => f,
            Err(e) => {
                eprintln!("warn: user manager: systemd1: {e}");
                return false;
            }
        };
        let mut served = false;
        if let Some(c) = &session {
            match crate::systemd1::serve_on_bus(&front, c) {
                Ok(()) => served = true,
                Err(e) => eprintln!("warn: user manager: systemd1 on the session bus: {e}"),
            }
        }
        if let Some(p) = private {
            match crate::systemd1::serve_private(&front, p) {
                Ok(()) => served = true,
                Err(e) => eprintln!("warn: user manager: {}: {e}", p.display()),
            }
        }
        self.bus = Some(Bus {
            front,
            requests,
            woken,
            session,
            answered: HashMap::new(),
            signals: Vec::new(),
            next_no_job: NO_JOB,
        });
        self.refresh_views();
        served
    }

    /// The `Type=dbus` services that are starting, each with the name it is to take.
    fn awaiting_names(&self) -> Vec<(UnitName, String)> {
        let ex = self.runner.executor();
        ex.graph()
            .units()
            .keys()
            .filter_map(|n| {
                let s = ex.service(n)?;
                let waits =
                    s.config().service_type == ServiceType::Dbus && s.state() == SubState::Start;
                let name = s.config().bus_name.clone().filter(|_| waits)?;
                Some((n.clone(), name))
            })
            .collect()
    }

    /// Waits for something to happen (a process, a timer, a request on the bus), handles it, and
    /// publishes the next timer.
    pub fn step(&mut self) {
        let now = Instant::now();
        let due = self.runner.executor().next_timer();
        let mut wait = match due {
            Some((at, _)) => at.saturating_duration_since(now).min(MAX_WAIT),
            None if self.bus.is_some() => IDLE_WAIT,
            None => MAX_WAIT,
        };
        if self.bus.as_ref().is_some_and(|b| b.session.is_some())
            && !self.awaiting_names().is_empty()
        {
            wait = wait.min(NAME_CHECK);
        }
        if let Some(at) = self
            .bus
            .as_ref()
            .and_then(|b| b.signals.iter().map(|s| s.0).min())
        {
            wait = wait.min(at.saturating_duration_since(now));
        }
        match &self.bus {
            Some(b) => self.runner.step_with(wait, Some(b.woken.as_fd())),
            None => self.runner.step(wait),
        }
        self.requests();
        for line in self.runner.take_log() {
            eprintln!("user manager: {line}");
        }
        let now = Instant::now();
        for (job, result) in self.runner.take_finished() {
            if !matches!(result, rookery::executor::JobResult::Done) {
                eprintln!("user manager: {job:?}: {result:?}");
            }
            if let Some(b) = &mut self.bus {
                let at = b.answered.remove(&job.id).map_or(now, |t| t + SETTLE);
                b.signals.push((
                    at,
                    job.id,
                    job.unit.to_string(),
                    Some(crate::systemd1::result_word(&result)),
                ));
            }
        }
        self.bus_names();
        if self.bus.is_some() {
            self.refresh_views();
        }
        self.signals();
        self.publish();
    }

    /// Handles what the bus asked since the last step.
    fn requests(&mut self) {
        let pending: Vec<Request> = match &self.bus {
            Some(b) => {
                let mut buf = [0u8; 64];
                while matches!((&b.woken).read(&mut buf), Ok(n) if n > 0) {}
                b.requests.try_iter().collect()
            }
            None => return,
        };
        for request in pending {
            match request {
                Request::Job {
                    unit,
                    ty,
                    mode,
                    reply,
                } => {
                    let answer = self.job(&unit, ty, &mode);
                    let now = Instant::now();
                    if let (Ok(id), Some(b)) = (&answer, &mut self.bus) {
                        if *id >= NO_JOB {
                            // Nothing to do: the job is over as soon as it is known.
                            b.signals
                                .push((now + SETTLE, *id, unit.clone(), Some("done")));
                        } else {
                            b.answered.insert(*id, now);
                        }
                        b.signals.push((now + SETTLE, *id, unit, None));
                    }
                    let _ = reply.send(answer);
                }
                Request::Load { unit, reply } => {
                    let answer = UnitName::parse(&unit)
                        .map_err(|_| {
                            UnitError::NoSuchUnit(format!("Unit name {unit} is not valid."))
                        })
                        .and_then(|n| self.load(&n));
                    let _ = reply.send(answer);
                }
                Request::ResetFailed(unit) => {
                    let names: Vec<UnitName> = match unit {
                        Some(u) => UnitName::parse(&u).into_iter().collect(),
                        None => self
                            .runner
                            .executor()
                            .graph()
                            .units()
                            .keys()
                            .cloned()
                            .collect(),
                    };
                    for n in names {
                        self.runner.reset_failed(&n);
                    }
                }
            }
        }
    }

    /// Reads `name` if the manager hasn't yet.
    fn load(&mut self, name: &UnitName) -> std::result::Result<(), UnitError> {
        if let Some(u) = self.runner.executor().graph().unit(name) {
            return load_error(name, &u.state);
        }
        let graph = DependencyGraph::load(&Loader::new(self.units.clone()), name, Scope::User);
        let state = graph
            .unit(name)
            .map_or(LoadState::NotFound, |u| u.state.clone());
        load_error(name, &state)?;
        self.runner.merge(graph);
        Ok(())
    }

    /// Queues `ty` for `unit`: the id of its job, or one of its own when nothing needed doing.
    fn job(&mut self, unit: &str, ty: JobType, mode: &str) -> std::result::Result<u32, UnitError> {
        let name = UnitName::parse(unit)
            .map_err(|_| UnitError::NoSuchUnit(format!("Unit name {unit} is not valid.")))?;
        self.load(&name)?;
        let refused = |e: rookery::job::TransactionError| {
            UnitError::TransactionIsDestructive(format!("{unit}: {e:?}"))
        };
        let mode = JobMode::parse(mode).map_err(refused)?;
        let jobs = self.runner.request(&name, ty, mode).map_err(refused)?;
        if let Some(job) = jobs.iter().find(|j| j.unit == name).or(jobs.first()) {
            return Ok(job.id);
        }
        let b = self.bus.as_mut().expect("requests come from the bus");
        b.next_no_job = b.next_no_job.wrapping_add(1).max(NO_JOB);
        Ok(b.next_no_job)
    }

    /// `Type=dbus`: tells the runner about each starting service whose name now has an owner.
    fn bus_names(&mut self) {
        let Some(session) = self.bus.as_ref().and_then(|b| b.session.clone()) else {
            return;
        };
        for (unit, name) in self.awaiting_names() {
            let owned = session
                .call_method(
                    Some("org.freedesktop.DBus"),
                    "/org/freedesktop/DBus",
                    Some("org.freedesktop.DBus"),
                    "NameHasOwner",
                    &(name.as_str(),),
                )
                .and_then(|m| m.body().deserialize::<bool>())
                .unwrap_or(false);
            if owned {
                self.runner.bus_name_acquired(&unit);
            }
        }
    }

    /// Copies what the bus shows of every unit.
    fn refresh_views(&mut self) {
        let Some(b) = &self.bus else { return };
        let ex = self.runner.executor();
        let views = ex
            .graph()
            .units()
            .iter()
            .map(|(name, unit)| {
                let text = name.to_string();
                let active = ex.active_state(name);
                let sub = ex
                    .service(name)
                    .map_or(sub_state(&text, active), |s| s.state().as_str());
                let description = unit
                    .assignments
                    .iter()
                    .rev()
                    .find(|a| a.section == "Unit" && a.key == "Description")
                    .map_or_else(|| text.clone(), |a| a.value.clone());
                let load = match &unit.state {
                    LoadState::Loaded => "loaded",
                    LoadState::NotFound => "not-found",
                    LoadState::Masked => "masked",
                    LoadState::Error(_) => "error",
                };
                let view = UnitView {
                    description,
                    load_state: load.into(),
                    active_state: active.as_str().into(),
                    sub_state: sub.into(),
                };
                (text, view)
            })
            .collect();
        *b.front
            .views
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = views;
        b.front.sync_units();
    }

    /// Sends the job signals whose time has come, `JobNew` before `JobRemoved`.
    fn signals(&mut self) {
        let Some(b) = &mut self.bus else { return };
        let now = Instant::now();
        let (mut due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut b.signals)
            .into_iter()
            .partition(|s| s.0 <= now);
        b.signals = later;
        due.sort_by_key(|s| (s.1, s.3.is_some()));
        for (_, id, unit, result) in due {
            match result {
                None => b.front.job_new(id, &unit),
                Some(r) => b.front.job_removed(id, &unit, r),
            }
        }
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

/// Replaces `path` in one step, so a reader never sees half a line. Readable by all whatever the
/// umask: with a root guest the host that reads it is another user.
fn write_whole(path: &Path, text: &str) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644))?;
    std::fs::rename(&tmp, path)
}

pub fn run() -> Result<i32> {
    let dir = crate::supervise::runtime_dir()?.join(crate::usersvc::DIR);
    std::fs::create_dir_all(&dir).context(dir.display())?;
    // What its services leave behind comes back to it, not to the keeper.
    crate::supervise::become_subreaper();
    let units = SearchPath::new(Scope::User, &UserDirs::from_env(), None);
    let mut manager = Manager::new(units, &dir)?;
    // `systemctl --user` looks for the manager at this socket, beside the keeper's directory.
    let private = dir.parent().map(|run| run.join("systemd").join("private"));
    let session = zbus::blocking::Connection::session().ok();
    if !manager.serve(session, private.as_deref()) && !manager.has_timers() {
        return Ok(0);
    }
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
    fn specifiers_have_the_user_s_facts() {
        let f = facts(UnitName::parse("a.service").unwrap());
        assert_eq!(f.uid, Some(rustix::process::getuid().as_raw()));
        assert!(f.xdg_runtime_dir.is_some(), "%t has a value");
        assert!(f.kernel_release.is_some(), "%v has a value");
        let os = "NAME=\"Fedora Linux\"\nID=fedora\nVERSION_ID=\"45\"\nIDX=no\n";
        assert_eq!(os_value(os, "ID").as_deref(), Some("fedora"));
        assert_eq!(os_value(os, "VERSION_ID").as_deref(), Some("45"));
        assert_eq!(os_value(os, "BUILD_ID"), None);
    }

    #[test]
    fn no_timers_means_no_manager_and_no_file() {
        let d = tempfile::tempdir().unwrap();
        let units = d.path().join("units");
        std::fs::create_dir_all(&units).unwrap();
        std::fs::write(d.path().join(NEXT_TIMER), "1 sleep\n").unwrap();
        assert!(!Manager::new(SearchPath::from_dirs([&units]), d.path())
            .unwrap()
            .has_timers());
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
        let mut m = Manager::new(SearchPath::from_dirs([&units]), d.path()).unwrap();
        assert!(m.has_timers(), "two timers are enabled");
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
        // Readable by a host that isn't the guest's user.
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(d.path().join(NEXT_TIMER))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o644);
    }

    /// The manager as a session sees it: units started by name over the bus, a `Type=dbus`
    /// service that is up once its name is taken, and the real `systemctl --user` on the socket
    /// it connects to.
    #[test]
    fn units_are_started_and_shown_over_the_bus() {
        use zbus::zvariant::{OwnedObjectPath, OwnedValue};
        let Some(daemon) = crate::test_support::BusGuard::session() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let addr = daemon.address.trim().to_string();
        let conn = || {
            zbus::blocking::connection::Builder::address(addr.as_str())
                .unwrap()
                .build()
                .unwrap()
        };
        let d = tempfile::tempdir().unwrap();
        let units = d.path().join("units");
        std::fs::create_dir_all(&units).unwrap();
        let unit = |name: &str, body: &str| {
            let text = format!("[Unit]\nDefaultDependencies=no\n{body}")
                .replace("DIR", &d.path().display().to_string());
            std::fs::write(units.join(name), text).unwrap();
        };
        unit(
            "hello.service",
            "Description=Says hello\n[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart=/bin/sh -c 'echo hi >> DIR/hello'\n",
        );
        unit(
            "again.service",
            "[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart=/bin/sh -c 'echo hi >> DIR/again'\n",
        );
        unit(
            "named.service",
            "[Service]\nType=dbus\nBusName=org.example.Rookery\nExecStart=/bin/sleep 60\n",
        );
        unit(
            "broken.service",
            "[Service]\nType=oneshot\nExecStart=/bin/false\n",
        );
        // `%U` and `%t` are the user's, and a `Type=notify` service is given a socket to say it
        // is ready on.
        unit(
            "paths.service",
            "[Service]\nType=oneshot\nExecStart=/bin/sh -c 'echo %U %t >> DIR/paths'\n",
        );
        let notify = std::process::Command::new("systemd-notify")
            .arg("--version")
            .output()
            .is_ok();
        unit(
            "ready.service",
            "[Service]\nType=notify\nNotifyAccess=all\nExecStart=/bin/sh -c 'systemd-notify --ready; exec sleep 60'\n",
        );
        // What a `Type=dbus` service requires, as a session's own units have it. The bus is
        // already there, and rookery takes a socket unit as up.
        unit("dbus.socket", "[Socket]\nListenStream=DIR/run/bus\n");

        let run = d.path().join("run");
        std::fs::create_dir_all(run.join("droidc")).unwrap();
        let private = run.join("systemd").join("private");
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let manager = {
            let (stop, units, run, private, session) = (
                stop.clone(),
                units.clone(),
                run.clone(),
                private.clone(),
                conn(),
            );
            std::thread::spawn(move || {
                let mut m =
                    Manager::new(SearchPath::from_dirs([&units]), &run.join("droidc")).unwrap();
                assert!(m.serve(Some(session), Some(&private)));
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    m.step();
                }
                // Stop what is still running.
                for name in ["named.service", "ready.service"] {
                    let _ = m.job(name, JobType::Stop, "replace");
                    let unit = UnitName::parse(name).unwrap();
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while m.runner.executor().active_state(&unit) != ActiveState::Inactive
                        && Instant::now() < deadline
                    {
                        m.step();
                    }
                }
            })
        };
        let app = conn();
        const MANAGER: &str = "org.freedesktop.systemd1.Manager";
        let deadline = Instant::now() + Duration::from_secs(10);
        while app
            .call_method(
                Some(crate::systemd1::NAME),
                crate::systemd1::PATH,
                Some(MANAGER),
                "Subscribe",
                &(),
            )
            .is_err()
        {
            assert!(Instant::now() < deadline, "the manager never took the name");
            std::thread::sleep(Duration::from_millis(20));
        }
        let proxy =
            zbus::blocking::Proxy::new(&app, crate::systemd1::NAME, crate::systemd1::PATH, MANAGER)
                .unwrap();
        let mut removed = proxy.receive_signal("JobRemoved").unwrap();
        let call = |method: &str, name: &str| -> zbus::Result<OwnedObjectPath> {
            app.call_method(
                Some(crate::systemd1::NAME),
                crate::systemd1::PATH,
                Some(MANAGER),
                method,
                &(name, "replace"),
            )?
            .body()
            .deserialize()
        };
        let mut result_of = |job: &OwnedObjectPath| -> String {
            loop {
                let m = removed.next().expect("the bus went away");
                let (_, path, _, result): (u32, OwnedObjectPath, String, String) =
                    m.body().deserialize().unwrap();
                if &path == job {
                    return result;
                }
            }
        };
        let state = |name: &str| -> String {
            let path: OwnedObjectPath = app
                .call_method(
                    Some(crate::systemd1::NAME),
                    crate::systemd1::PATH,
                    Some(MANAGER),
                    "LoadUnit",
                    &(name,),
                )
                .unwrap()
                .body()
                .deserialize()
                .unwrap();
            app.call_method(
                Some(crate::systemd1::NAME),
                path.as_str(),
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.freedesktop.systemd1.Unit", "ActiveState"),
            )
            .unwrap()
            .body()
            .deserialize::<OwnedValue>()
            .unwrap()
            .try_into()
            .unwrap()
        };

        // A unit nobody had read is read, started, and its job ends done.
        let job = call("StartUnit", "hello.service").unwrap();
        assert_eq!(result_of(&job), "done");
        assert_eq!(
            std::fs::read_to_string(d.path().join("hello")).unwrap(),
            "hi\n"
        );
        assert_eq!(state("hello.service"), "active");
        // Started again there is nothing to do, and that job ends done too.
        let job = call("StartUnit", "hello.service").unwrap();
        assert_eq!(result_of(&job), "done");
        assert_eq!(
            std::fs::read_to_string(d.path().join("hello")).unwrap(),
            "hi\n"
        );
        // Specifiers in a command line have the user's values.
        let job = call("StartUnit", "paths.service").unwrap();
        assert_eq!(result_of(&job), "done");
        assert_eq!(
            std::fs::read_to_string(d.path().join("paths")).unwrap(),
            format!(
                "{} {}\n",
                rustix::process::getuid().as_raw(),
                crate::supervise::runtime_dir().unwrap().display()
            )
        );
        // A service that says it is ready is started then, not when its start times out.
        if notify {
            let job = call("StartUnit", "ready.service").unwrap();
            assert_eq!(result_of(&job), "done");
            assert_eq!(state("ready.service"), "active");
        } else {
            eprintln!("skipped: no systemd-notify");
        }
        // One that fails says so; one that isn't there is refused by name.
        let job = call("StartUnit", "broken.service").unwrap();
        assert_eq!(result_of(&job), "failed");
        assert_eq!(state("broken.service"), "failed");
        let missing = call("StartUnit", "missing.service");
        assert!(format!("{missing:?}").contains("NoSuchUnit"), "{missing:?}");
        assert_eq!(state("missing.service"), "inactive");

        // Type=dbus: starting until its name has an owner on the bus.
        let job = call("StartUnit", "named.service").unwrap();
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(state("named.service"), "activating");
        let owner = conn();
        owner.request_name("org.example.Rookery").unwrap();
        assert_eq!(result_of(&job), "done");
        assert_eq!(state("named.service"), "active");

        let rows: Vec<crate::systemd1::UnitRow> = app
            .call_method(
                Some(crate::systemd1::NAME),
                crate::systemd1::PATH,
                Some(MANAGER),
                "ListUnitsByPatterns",
                &(vec!["active"], vec!["h*.service"]),
            )
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].0.as_str(), rows[0].1.as_str()),
            ("hello.service", "Says hello")
        );

        // The real systemctl, on the socket it looks for.
        if std::process::Command::new("systemctl")
            .arg("--version")
            .output()
            .is_ok()
        {
            let systemctl = |args: &[&str]| {
                std::process::Command::new("systemctl")
                    .arg("--user")
                    .args(args)
                    .env("XDG_RUNTIME_DIR", &run)
                    .env_remove("DBUS_SESSION_BUS_ADDRESS")
                    .output()
                    .unwrap()
            };
            let out = systemctl(&["start", "again.service"]);
            assert!(out.status.success(), "{out:?}");
            assert_eq!(
                std::fs::read_to_string(d.path().join("again")).unwrap(),
                "hi\n"
            );
            let out = systemctl(&["is-active", "again.service"]);
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim(),
                "active",
                "{out:?}"
            );
            let out = systemctl(&["start", "broken.service"]);
            assert!(!out.status.success(), "{out:?}");
            let out = systemctl(&["stop", "again.service"]);
            assert!(out.status.success(), "{out:?}");
            let out = systemctl(&["is-active", "again.service"]);
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim(),
                "inactive",
                "{out:?}"
            );
        } else {
            eprintln!("skipped: no systemctl");
        }

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        // A request wakes it, so it sees the flag at once.
        let _ = app.call_method(
            Some(crate::systemd1::NAME),
            crate::systemd1::PATH,
            Some(MANAGER),
            "ResetFailed",
            &(),
        );
        manager.join().unwrap();
    }
}
