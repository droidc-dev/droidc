//! Portal starts that always get an answer (#305).
//!
//! Under `systemd --user` the session bus hands every start of a D-Bus service with a `SystemdService=`
//! to systemd and waits for its name. systemd tells the bus when a start job can't be queued (a masked
//! unit), and nothing after that: a unit skipped by a condition, one whose `Requisite=` isn't active, one
//! that exits as it starts. Whoever asked then waits out its own 25 s call timeout. `xdg-desktop-portal`
//! asks for a desktop's backend once per portal as it starts, so one backend that can't start holds it
//! past its own start timeout, and every GTK app waits 25 s for each portal it asks for.
//!
//! That is the normal state of things with no desktop session running, which is how Selkie opens an app
//! on its own: `xdg-desktop-portal.service` (since 1.21) and `xdg-desktop-portal-gnome.service` want
//! `graphical-session.target` active, and droidc's own condition on the backends (see
//! `supervise::configure_user_units`) wants a session's display.
//!
//! So droidc answers for the start itself. [`offer`] writes the portal's and its backends' D-Bus service
//! files again under `$XDG_RUNTIME_DIR/dbus-1/services`, the standard directory for a session's transient
//! services, which outranks the image's. Without a `SystemdService=`, the bus runs `Exec=`, here
//! `droidc portal-start`, and tells callers at once when that exits. [`run`] has systemd start the unit
//! as before, waits for the name, and exits when the unit can't take it.
//!
//! Outside a graphical session it starts a second unit for the portal or backend
//! ([`outside_session_unit`]), one that doesn't want a session (#399): GNOME's backend then serves the
//! settings portal alone, which needs no display, and the others use the display an app on its own is
//! shown on ([`DISPLAY`]) or exit. [`end_outside_session`] stops these when a session starts, which has
//! its own.
//!
//! The portal asks for its backends only as it starts, so one that started before there was a display
//! goes without those that need one for good. [`run`] leaves a note of that ([`NO_DISPLAY`]), and
//! [`display_is_up`] has it start again for the first app that comes with a display.

use crate::error::{Context, Error, Result};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use zbus::blocking::Connection;

const FRONTEND: &str = "org.freedesktop.portal.Desktop";
/// Every backend's name, by the portals' convention, and nothing else's: the permission store is
/// `org.freedesktop.impl.portal.PermissionStore`.
const BACKEND_PREFIX: &str = "org.freedesktop.impl.portal.desktop.";
const GTK_BACKEND: &str = "org.freedesktop.impl.portal.desktop.gtk";
/// droidc's own backends answer for themselves (see `file_chooser.rs`).
const OURS: &str = xdg_desktop_portal_droidc::BUS_NAME;

/// First line of every file written here, so that [`withdraw`] removes no one else's.
const MARK: &str = "# Written by droidc (droidc#305)";
const UNIT_PREFIX: &str = "droidc-outside-session-";

/// The display that what runs outside a session uses, under `$XDG_RUNTIME_DIR`: with none named, every
/// toolkit takes this one, and it is where the host shows an app on its own.
const DISPLAY: &str = "wayland-0";

/// Under `$XDG_RUNTIME_DIR` while the portal that runs outside a session is one that started with no
/// display.
const NO_DISPLAY: &str = "droidc/portal-without-display";

/// The bus gives a service two minutes (`service_start_timeout` in dbus-daemon's `session.conf`).
const DEADLINE: Duration = Duration::from_secs(115);

/// The frontend asks for the same backend a dozen times in a row as it starts. One that found no display
/// is not tried again for this long, as each try takes a good part of a second.
const FAILED_RECENTLY: Duration = Duration::from_secs(2);

/// How long units get to end, at most.
const SETTLE: Duration = Duration::from_secs(5);

/// What a D-Bus service file says about starting its name.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Service {
    name: String,
    exec: String,
    unit: String,
}

/// The name, command and unit of a service file; `None` for one systemd doesn't start.
fn parse_service(text: &str) -> Option<(String, Option<Service>)> {
    let (mut section, mut name, mut exec, mut unit) = (false, None, None, None);
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            section = line == "[D-BUS Service]";
        } else if let Some((k, v)) = line.split_once('=').filter(|_| section) {
            let v = Some(v.trim().to_string()).filter(|v| !v.is_empty());
            match k.trim() {
                "Name" => name = v,
                "Exec" => exec = v,
                "SystemdService" => unit = v,
                _ => {}
            }
        }
    }
    let name = name?;
    let service = exec.zip(unit).map(|(exec, unit)| Service {
        name: name.clone(),
        exec,
        unit,
    });
    Some((name, service))
}

/// The portal frontend and the backends that systemd starts, as the bus finds them in `data_dirs`: the
/// first file for a name counts.
fn services(data_dirs: &[PathBuf]) -> Vec<Service> {
    let mut found: BTreeMap<String, Option<Service>> = BTreeMap::new();
    for dir in data_dirs {
        let Ok(entries) = fs::read_dir(dir.join("dbus-1/services")) else {
            continue;
        };
        for e in entries.flatten() {
            let path = e.path();
            if path.extension().is_none_or(|x| x != "service") {
                continue;
            }
            let Some((name, service)) = fs::read_to_string(&path)
                .ok()
                .and_then(|t| parse_service(&t))
            else {
                continue;
            };
            if name == FRONTEND || (name.starts_with(BACKEND_PREFIX) && name != OURS) {
                found.entry(name).or_insert(service);
            }
        }
    }
    found.into_values().flatten().collect()
}

/// Whether the portal frontend needs `XDG_CURRENT_DESKTOP` to find a backend outside a session. With no
/// desktop named it takes the GTK backend, which an app on its own can use whatever the desktop is. An
/// image without that one (Plasma's) has only its desktop's own.
pub fn needs_desktop(data_dirs: &[PathBuf]) -> bool {
    let has = |name: &str| {
        data_dirs.iter().any(|d| {
            d.join("dbus-1/services")
                .join(format!("{name}.service"))
                .is_file()
        })
    };
    has(FRONTEND) && !has(GTK_BACKEND)
}

/// Whether `unit` can be put in a file name and a command line as it is.
fn plain_unit(unit: &str) -> bool {
    unit.ends_with(".service")
        && unit
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.@:".contains(&b))
}

/// The unit that stands in for `unit` outside a session.
pub fn outside_session_name(unit: &str) -> String {
    format!("{UNIT_PREFIX}{unit}")
}

/// The portal's or a backend's unit for when no graphical session runs. The image's own is made for a
/// session: the portal's and GNOME's refuse to start without one, and the display a backend would get is
/// the session's. No `BusName=`: systemd loads only one unit for each name, and [`start`] waits for the
/// name itself. No start limit, as an app on its own may come and go many times.
fn outside_session_unit(s: &Service) -> String {
    format!(
        "{MARK}\n[Unit]\nDescription={} outside a graphical session\nStartLimitIntervalSec=0\n\n\
         [Service]\nType=simple\nExecStart={}\nEnvironment=QT_QPA_PLATFORM=wayland\n\
         Slice=session.slice\n",
        s.unit,
        s.exec.replace('%', "%%")
    )
}

fn service_file(s: &Service, droidc: &Path) -> String {
    format!(
        "{MARK}\n[D-BUS Service]\nName={}\nExec={} portal-start {} {}\n",
        s.name,
        droidc.display(),
        s.name,
        s.unit
    )
}

/// Has the session bus ask droidc to start the portal and its backends. Before the bus and the user
/// manager start, which read these files then.
pub fn offer(runtime: &Path, data_dirs: &[PathBuf], droidc: &Path) -> Result<()> {
    withdraw(runtime);
    let units = runtime.join("systemd/user");
    let bus = runtime.join("dbus-1/services");
    let found: Vec<Service> = services(data_dirs)
        .into_iter()
        .filter(|s| plain_unit(&s.unit))
        .collect();
    if found.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(&units).context(units.display())?;
    // Private, as the bus makes them.
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&bus)
        .context(bus.display())?;
    let write = |at: PathBuf, text: String| {
        // Someone else's transient service or unit is theirs.
        if at.symlink_metadata().is_ok() {
            return Ok(());
        }
        fs::write(&at, text).context(at.display())
    };
    for s in &found {
        write(
            units.join(outside_session_name(&s.unit)),
            outside_session_unit(s),
        )?;
        // The bus wants a transient service's file named after it.
        write(
            bus.join(format!("{}.service", s.name)),
            service_file(s, droidc),
        )?;
    }
    Ok(())
}

/// Removes what [`offer`] wrote: a bus that starts services itself needs none of it.
pub fn withdraw(runtime: &Path) {
    for dir in ["dbus-1/services", "systemd/user"] {
        for e in fs::read_dir(runtime.join(dir))
            .into_iter()
            .flatten()
            .flatten()
        {
            let path = e.path();
            if path.is_file() && fs::read_to_string(&path).is_ok_and(|t| t.starts_with(MARK)) {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

const SYSTEMD: Option<&str> = Some("org.freedesktop.systemd1");
const MANAGER_PATH: &str = "/org/freedesktop/systemd1";
const MANAGER: Option<&str> = Some("org.freedesktop.systemd1.Manager");
const PROPERTIES: Option<&str> = Some("org.freedesktop.DBus.Properties");

/// Whether the user manager's environment names a display, which it does while a session runs (see
/// `supervise::activate_graphical_session`).
fn has_display(env: &[String]) -> bool {
    env.iter().any(|kv| {
        kv.split_once('=')
            .is_some_and(|(k, v)| matches!(k, "WAYLAND_DISPLAY" | "DISPLAY") && !v.is_empty())
    })
}

fn owned(c: &Connection, name: &str) -> zbus::Result<bool> {
    c.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "NameHasOwner",
        &(name,),
    )?
    .body()
    .deserialize()
}

/// One of `unit`'s properties.
fn property<T>(c: &Connection, unit: &str, name: &str) -> zbus::Result<T>
where
    T: TryFrom<zbus::zvariant::OwnedValue, Error = zbus::zvariant::Error>,
{
    let path: zbus::zvariant::OwnedObjectPath = c
        .call_method(SYSTEMD, MANAGER_PATH, MANAGER, "LoadUnit", &(unit,))?
        .body()
        .deserialize()?;
    let v: zbus::zvariant::OwnedValue = c
        .call_method(
            SYSTEMD,
            path,
            PROPERTIES,
            "Get",
            &("org.freedesktop.systemd1.Unit", name),
        )?
        .body()
        .deserialize()?;
    Ok(T::try_from(v)?)
}

/// Whether `unit` failed within the last [`FAILED_RECENTLY`], or is failing now.
fn just_failed(c: &Connection, unit: &str) -> bool {
    match property::<String>(c, unit, "ActiveState").as_deref() {
        Ok("deactivating") => true,
        Ok("failed") => {
            let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
            let now = Duration::new(now.tv_sec as u64, now.tv_nsec as u32);
            property::<u64>(c, unit, "InactiveEnterTimestampMonotonic")
                .is_ok_and(|t| now.saturating_sub(Duration::from_micros(t)) < FAILED_RECENTLY)
        }
        _ => false,
    }
}

/// Starts `unit` and waits until `name` is on the bus. An error says why it won't be.
fn start(c: &Connection, name: &str, unit: &str) -> Result<()> {
    let failed = |e: zbus::Error| Error::internal(format!("starting {unit}: {e}"));
    c.call_method(
        SYSTEMD,
        MANAGER_PATH,
        MANAGER,
        "StartUnit",
        &(unit, "replace"),
    )
    .map_err(failed)?;
    let deadline = Instant::now() + DEADLINE;
    let mut pause = Duration::from_millis(5);
    loop {
        // The job before the state, and the state before the name: once the job is gone the state is
        // what it came to, and a unit that has the name by then is active.
        let waiting = queued(c, unit);
        let state: String = property(c, unit, "ActiveState").map_err(failed)?;
        if owned(c, name).map_err(failed)? {
            return Ok(());
        }
        if !waiting && !matches!(state.as_str(), "active" | "activating" | "reloading") {
            return Err(Error::internal(format!(
                "{unit} did not start (see `systemctl --user status {unit}`)"
            )));
        }
        if Instant::now() >= deadline {
            return Err(Error::internal(format!(
                "{unit} is {state}, but {name} is not on the bus"
            )));
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(100));
    }
}

/// Whether the user manager still has a job for `unit`.
fn queued(c: &Connection, unit: &str) -> bool {
    type Job = (
        u32,
        String,
        String,
        String,
        zbus::zvariant::OwnedObjectPath,
        zbus::zvariant::OwnedObjectPath,
    );
    c.call_method(SYSTEMD, MANAGER_PATH, MANAGER, "ListJobs", &())
        .and_then(|m| m.body().deserialize::<Vec<Job>>())
        .is_ok_and(|jobs| jobs.iter().any(|j| j.1 == unit))
}

/// Whether a graphical session runs, by the user manager's environment.
pub fn in_session(c: &Connection) -> zbus::Result<bool> {
    let env: zbus::zvariant::OwnedValue = c
        .call_method(
            SYSTEMD,
            MANAGER_PATH,
            PROPERTIES,
            "Get",
            &("org.freedesktop.systemd1.Manager", "Environment"),
        )?
        .body()
        .deserialize()?;
    Ok(has_display(&Vec::<String>::try_from(env)?))
}

/// `droidc portal-start NAME UNIT`, run by the session bus to start `name`.
pub fn run(name: &str, unit: &str) -> Result<()> {
    let bus = |e: zbus::Error| Error::internal(format!("session bus: {e}"));
    let c = Connection::session().map_err(bus)?;
    if in_session(&c).map_err(bus)? {
        return start(&c, name, unit);
    }
    let unit = outside_session_name(unit);
    if name.starts_with(BACKEND_PREFIX) {
        if just_failed(&c, &unit) {
            return Err(Error::internal(format!("{unit} failed a moment ago")));
        }
        return start(&c, name, &unit);
    }
    let runtime = crate::supervise::runtime_dir()?;
    if has_app_display(&runtime) {
        let _ = fs::remove_file(runtime.join(NO_DISPLAY));
        return start(&c, name, &unit);
    }
    // Without the note the portal only stays as it started.
    let note = runtime.join(NO_DISPLAY);
    if let Err(e) =
        fs::create_dir_all(runtime.join("droidc")).and_then(|()| fs::write(&note, &unit))
    {
        eprintln!("warn: portal-start: {}: {e}", note.display());
    }
    start(&c, name, &unit)?;
    // A display that came up meanwhile may have been too late for some of the backends, and an app that
    // came with it may have looked for the note before it was there.
    display_is_up(&runtime, || Ok(c));
    Ok(())
}

/// Whether there is a display for what runs outside a session.
fn has_app_display(runtime: &Path) -> bool {
    crate::displays::socket_live(&runtime.join(DISPLAY))
}

/// Has a portal that started with no display start again if there is one now, so it finds the backends
/// that need one. Called before an app on its own starts; `bus` connects to the session bus, when
/// there is such a portal. Returns whether it did.
pub fn display_is_up(runtime: &Path, bus: impl FnOnce() -> zbus::Result<Connection>) -> bool {
    let note = runtime.join(NO_DISPLAY);
    if !note.exists() || !has_app_display(runtime) {
        return false;
    }
    // One does it, and whoever comes meanwhile waits until it is done: an app would meet the portal that
    // is about to go.
    let Ok(lock) = fs::File::open(&note) else {
        return false;
    };
    let locked = crate::usersvc::lock(&lock, rustix::fs::FlockOperation::LockExclusive);
    if !locked.is_ok_and(|l| l) || !note.exists() {
        return false;
    }
    let (Ok(unit), Ok(c)) = (fs::read_to_string(&note), bus()) else {
        return false;
    };
    // The backends failed for want of a display, a moment ago perhaps (see [`just_failed`]). One that is
    // still ending has no failure to forget yet: on a guest's cgroup tree that takes a while.
    let deadline = Instant::now() + SETTLE;
    for failed in outside_session_units(runtime) {
        while property::<String>(&c, &failed, "ActiveState").is_ok_and(|s| s == "deactivating")
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = c.call_method(
            SYSTEMD,
            MANAGER_PATH,
            MANAGER,
            "ResetFailedUnit",
            &(failed.as_str(),),
        );
    }
    let restarted = c
        .call_method(
            SYSTEMD,
            MANAGER_PATH,
            MANAGER,
            "TryRestartUnit",
            &(unit.as_str(), "replace"),
        )
        .is_ok();
    // The one that is going still has the name, and would take an app's call with it.
    if restarted {
        wait_for_jobs(&c, &[unit]);
    }
    let _ = fs::remove_file(&note);
    restarted
}

/// Waits until the user manager is done with the jobs it has for `units`, within [`SETTLE`].
fn wait_for_jobs(c: &Connection, units: &[String]) {
    let deadline = Instant::now() + SETTLE;
    while units.iter().any(|u| queued(c, u)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The units that [`offer`] wrote.
fn outside_session_units(runtime: &Path) -> impl Iterator<Item = String> {
    fs::read_dir(runtime.join("systemd/user"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with(UNIT_PREFIX) && n.ends_with(".service"))
}

/// Stops the portal and the backends that were started outside a session, whose names the session's own
/// need, and waits for them to go (within a few seconds).
pub fn end_outside_session(c: &Connection, runtime: &Path) {
    let _ = fs::remove_file(runtime.join(NO_DISPLAY));
    // One that never ran isn't loaded, and stopping it fails, which is as good.
    let stopping: Vec<String> = outside_session_units(runtime)
        .filter(|unit| {
            c.call_method(
                SYSTEMD,
                MANAGER_PATH,
                MANAGER,
                "StopUnit",
                &(unit.as_str(), "replace"),
            )
            .is_ok()
        })
        .collect();
    wait_for_jobs(c, &stopping);
}

#[cfg(test)]
mod tests {
    use super::*;

    const GTK: &str = "[D-BUS Service]\nName=org.freedesktop.impl.portal.desktop.gtk\n\
                       Exec=/usr/libexec/xdg-desktop-portal-gtk\n\
                       SystemdService=xdg-desktop-portal-gtk.service\n";

    fn image(dir: &Path, files: &[(&str, &str)]) -> PathBuf {
        let services = dir.join("dbus-1/services");
        fs::create_dir_all(&services).unwrap();
        for (name, text) in files {
            fs::write(services.join(name), text).unwrap();
        }
        dir.to_path_buf()
    }

    fn frontend() -> String {
        format!(
            "[D-BUS Service]\nName={FRONTEND}\nExec=/usr/libexec/xdg-desktop-portal\n\
             SystemdService=xdg-desktop-portal.service\nAssumedAppArmorLabel=unconfined\n"
        )
    }

    #[test]
    fn service_files_are_read() {
        let (name, s) = parse_service(GTK).unwrap();
        assert_eq!(name, GTK_BACKEND);
        let s = s.unwrap();
        assert_eq!(s.exec, "/usr/libexec/xdg-desktop-portal-gtk");
        assert_eq!(s.unit, "xdg-desktop-portal-gtk.service");
        // Started by the bus itself: nothing to do.
        let (name, s) = parse_service("[D-BUS Service]\nName = a.b\nExec=/bin/x\n").unwrap();
        assert_eq!((name.as_str(), s), ("a.b", None));
        assert_eq!(parse_service("Name=a.b\n[Other]\nName=c.d\n"), None);
        assert_eq!(parse_service("[D-BUS Service]\nName=\n"), None);
    }

    #[test]
    fn only_portals_that_systemd_starts_are_offered() {
        let d = tempfile::tempdir().unwrap();
        let front = frontend();
        let first = image(
            &d.path().join("local"),
            // The user's own, which the bus starts itself, stands in for the image's.
            &[(
                "gnome.service",
                "[D-BUS Service]\nName=org.freedesktop.impl.portal.desktop.gnome\nExec=/bin/mine\n",
            )],
        );
        let image = image(
            &d.path().join("share"),
            &[
                ("org.freedesktop.portal.Desktop.service", front.as_str()),
                ("org.freedesktop.impl.portal.desktop.gtk.service", GTK),
                (
                    "org.freedesktop.impl.portal.desktop.gnome.service",
                    "[D-BUS Service]\nName=org.freedesktop.impl.portal.desktop.gnome\nExec=/bin/g\n\
                     SystemdService=g.service\n",
                ),
                (
                    "org.freedesktop.impl.portal.PermissionStore.service",
                    "[D-BUS Service]\nName=org.freedesktop.impl.portal.PermissionStore\nExec=/bin/p\n\
                     SystemdService=p.service\n",
                ),
                ("notes.txt", GTK),
                ("broken.service", "nothing"),
            ],
        );
        let found = services(&[first, d.path().join("none"), image]);
        let names: Vec<&str> = found.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, [GTK_BACKEND, FRONTEND]);
    }

    #[test]
    fn the_bus_asks_droidc_and_each_gets_a_unit_of_its_own() {
        let d = tempfile::tempdir().unwrap();
        let run = d.path().join("run");
        let front = frontend();
        let odd = GTK
            .replace("desktop.gtk", "desktop.odd")
            .replace("-gtk.service", "-gtk.service extra");
        let data = image(
            &d.path().join("share"),
            &[
                ("front.service", front.as_str()),
                ("gtk.service", GTK),
                ("odd.service", odd.as_str()),
            ],
        );
        offer(&run, &[data], Path::new("/usr/bin/droidc")).unwrap();
        let bus = run.join("dbus-1/services");
        let read = |p: PathBuf| fs::read_to_string(p).unwrap();
        assert_eq!(
            read(bus.join(format!("{GTK_BACKEND}.service"))),
            format!(
                "{MARK}\n[D-BUS Service]\nName={GTK_BACKEND}\nExec=/usr/bin/droidc portal-start \
                 {GTK_BACKEND} xdg-desktop-portal-gtk.service\n"
            )
        );
        assert!(read(bus.join(format!("{FRONTEND}.service")))
            .ends_with("portal-start org.freedesktop.portal.Desktop xdg-desktop-portal.service\n"));
        // A unit name that isn't one can't get into a command line.
        assert_eq!(fs::read_dir(&bus).unwrap().count(), 2);
        let units = run.join("systemd/user");
        let unit = read(units.join("droidc-outside-session-xdg-desktop-portal-gtk.service"));
        let lines: Vec<&str> = unit.lines().collect();
        assert!(lines.contains(&"ExecStart=/usr/libexec/xdg-desktop-portal-gtk"));
        // systemd refuses a second unit for a bus name.
        assert!(!unit.contains("BusName="));
        assert!(!unit.contains("graphical-session.target"));
        // The frontend's own wants a session too (#399).
        let unit = read(units.join("droidc-outside-session-xdg-desktop-portal.service"));
        assert!(unit.contains("\nExecStart=/usr/libexec/xdg-desktop-portal\n"));
        assert!(!unit.contains("BusName=") && !unit.contains("graphical-session.target"));
        assert_eq!(fs::read_dir(&units).unwrap().count(), 2);

        // What others put there stays, and wins.
        let theirs = bus.join(format!("{FRONTEND}.service"));
        fs::write(&theirs, "theirs").unwrap();
        fs::write(units.join("mine.service"), "[Unit]\n").unwrap();
        offer(&run, &[d.path().join("share")], Path::new("/new/droidc")).unwrap();
        assert_eq!(read(theirs.clone()), "theirs");
        assert!(read(bus.join(format!("{GTK_BACKEND}.service"))).contains("Exec=/new/droidc "));
        withdraw(&run);
        assert_eq!(read(theirs), "theirs");
        assert_eq!(fs::read_dir(&bus).unwrap().count(), 1);
        assert_eq!(fs::read_dir(&units).unwrap().count(), 1);
    }

    #[test]
    fn an_image_with_no_portal_gets_nothing() {
        let d = tempfile::tempdir().unwrap();
        let run = d.path().join("run");
        offer(
            &run,
            &[d.path().to_path_buf()],
            Path::new("/usr/bin/droidc"),
        )
        .unwrap();
        assert!(!run.exists());
    }

    #[test]
    fn a_desktop_is_named_only_where_the_gtk_backend_is_missing() {
        let d = tempfile::tempdir().unwrap();
        let share = d.path().join("share");
        assert!(!needs_desktop(std::slice::from_ref(&share)));
        let front = frontend();
        image(
            &share,
            &[("org.freedesktop.portal.Desktop.service", front.as_str())],
        );
        assert!(needs_desktop(std::slice::from_ref(&share)));
        let local = image(
            &d.path().join("local"),
            &[("org.freedesktop.impl.portal.desktop.gtk.service", GTK)],
        );
        assert!(!needs_desktop(&[local, share]));
    }

    #[test]
    fn a_session_is_told_by_its_display() {
        let env = |v: &[&str]| has_display(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(env(&["LANG=C", "WAYLAND_DISPLAY=wayland-1"]));
        assert!(env(&["DISPLAY=:0"]));
        assert!(!env(&[
            "DISPLAY=",
            "XDG_CURRENT_DESKTOP=GNOME",
            "GNOME_SETUP_DISPLAY=:1"
        ]));
        assert!(!env(&[]));
    }
}
