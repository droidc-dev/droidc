//! `droidc login1`: a stand-in for `systemd-logind` on the system bus.
//!
//! There is no logind in the guest (no systemd PID 1, no cgroups). GNOME still talks to
//! `org.freedesktop.login1`: gnome-shell/mutter and gnome-session look up their session, the power
//! menu asks what is allowed, and `Inhibit` hands out fds. This serves exactly one session, one seat
//! and one user, all permanently active, and refuses what cannot work here (`TakeDevice`, power
//! operations). It also writes the `/run/systemd/{sessions,seats,users}` state files that
//! libsystemd's `sd_session_*`/`sd_uid_*` read without asking the bus.
//!
//! The session's `LockedHint` and `IdleHint` (and the seat's, user's and manager's `IdleHint`) are kept
//! as set with `SetLockedHint`/`SetIdleHint`, which is how `droidc host-link` passes on Android's lock
//! and screen state; the `Lock` and `Unlock` calls still change nothing, since Android does the locking.
//!
//! The first cut covers what the supervisor's session needs; widen it from a `busctl monitor` trace of
//! a real login (see `docs/systemd-on-proot.md`), not by guessing.

use crate::error::{Context, Error, Result};
use std::fs;
use std::path::{Path, PathBuf};
use zbus::fdo;
use zbus::zvariant::{ObjectPath, OwnedFd, OwnedObjectPath};

pub const NAME: &str = "org.freedesktop.login1";
const MANAGER_PATH: &str = "/org/freedesktop/login1";
const SEAT: &str = "seat0";
const SESSION_ID: &str = "1";
const SESSION_CLASS: &str = "user";
const SESSION_TTY: &str = "";

/// Who the single session belongs to.
#[derive(Debug, Clone)]
pub struct Identity {
    pub uid: u32,
    pub gid: u32,
    pub user: String,
    /// The supervisor: the session leader.
    pub leader: u32,
    pub desktop: String,
    pub started_usec: u64,
}

impl Identity {
    /// The calling process's identity, with the desktop name from `XDG_CURRENT_DESKTOP`.
    pub fn current() -> Identity {
        let uid = rustix::process::getuid().as_raw();
        let gid = rustix::process::getgid().as_raw();
        let user = user_name(uid, Path::new("/etc/passwd"))
            .or_else(|| std::env::var("USER").ok().filter(|u| !u.is_empty()))
            .unwrap_or_else(|| uid.to_string());
        let started_usec = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_micros() as u64)
            .unwrap_or(0);
        Identity {
            uid,
            gid,
            user,
            leader: rustix::process::getppid().map_or(0, |p| p.as_raw_nonzero().get() as u32),
            desktop: std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
            started_usec,
        }
    }
}

fn user_name(uid: u32, passwd: &Path) -> Option<String> {
    let text = fs::read_to_string(passwd).ok()?;
    text.lines().find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        (f.len() > 2 && f[2].parse::<u32>().ok() == Some(uid)).then(|| f[0].to_string())
    })
}

// systemd's bus_label_escape: a leading digit is escaped, so session "1" lives at `session/_31`;
// user paths are `_<uid>`; seat0 needs no escaping.
fn session_path() -> OwnedObjectPath {
    path(&format!("/org/freedesktop/login1/session/_3{SESSION_ID}"))
}
fn seat_path() -> OwnedObjectPath {
    path(&format!("/org/freedesktop/login1/seat/{SEAT}"))
}
fn user_path(uid: u32) -> OwnedObjectPath {
    path(&format!("/org/freedesktop/login1/user/_{uid}"))
}
fn path(p: &str) -> OwnedObjectPath {
    ObjectPath::try_from(p.to_string()).unwrap().into()
}

fn not_supported(what: &str) -> fdo::Error {
    fdo::Error::NotSupported(format!("{what} is not available in this environment"))
}

/// The session's lock and idle state, shared by every object that reports it.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Hints {
    pub locked: bool,
    pub idle: bool,
    /// When `idle` last changed, in µs of `CLOCK_REALTIME` and `CLOCK_MONOTONIC`, as logind keeps it.
    pub idle_since: u64,
    pub idle_since_monotonic: u64,
}

impl Hints {
    /// Sets `idle`, stamping the change; false if it was already so.
    pub fn set_idle(&mut self, idle: bool, now: (u64, u64)) -> bool {
        if self.idle == idle {
            return false;
        }
        self.idle = idle;
        (self.idle_since, self.idle_since_monotonic) = now;
        true
    }
}

type SharedHints = std::sync::Arc<std::sync::Mutex<Hints>>;

fn hints(h: &SharedHints) -> Hints {
    *h.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn usec(clock: rustix::time::ClockId) -> u64 {
    let t = rustix::time::clock_gettime(clock);
    u64::try_from(t.tv_sec).unwrap_or(0) * 1_000_000 + u64::try_from(t.tv_nsec).unwrap_or(0) / 1000
}

/// Tells every object's listeners that the idle hint changed. Best effort.
async fn announce_idle(conn: &zbus::Connection, uid: u32) {
    let os = conn.object_server();
    if let Ok(i) = os.interface::<_, Session>(session_path()).await {
        let (g, e) = (i.get().await, i.signal_emitter().clone());
        let _ = g.idle_hint_changed(&e).await;
        let _ = g.idle_since_hint_changed(&e).await;
        let _ = g.idle_since_hint_monotonic_changed(&e).await;
    }
    if let Ok(i) = os.interface::<_, Seat>(seat_path()).await {
        let _ = i.get().await.idle_hint_changed(i.signal_emitter()).await;
    }
    if let Ok(i) = os.interface::<_, User>(user_path(uid)).await {
        let _ = i.get().await.idle_hint_changed(i.signal_emitter()).await;
    }
    if let Ok(i) = os.interface::<_, Manager>(MANAGER_PATH).await {
        let _ = i.get().await.idle_hint_changed(i.signal_emitter()).await;
    }
}

struct Manager {
    id: Identity,
    hints: SharedHints,
}

type SessionRow = (
    String,
    u32,
    String,
    String,
    u32,
    String,
    String,
    bool,
    u64,
    OwnedObjectPath,
);
type InhibitorRow = (String, String, String, String, u32, u32);

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl Manager {
    fn get_session(&self, id: &str) -> fdo::Result<OwnedObjectPath> {
        match id {
            SESSION_ID | "auto" | "self" => Ok(session_path()),
            _ => Err(fdo::Error::Failed(format!("No session '{id}' known"))),
        }
    }
    #[zbus(name = "GetSessionByPID")]
    fn get_session_by_pid(&self, _pid: u32) -> OwnedObjectPath {
        session_path()
    }
    fn get_seat(&self, id: &str) -> fdo::Result<OwnedObjectPath> {
        match id {
            SEAT | "auto" => Ok(seat_path()),
            _ => Err(fdo::Error::Failed(format!("No seat '{id}' known"))),
        }
    }
    fn get_user(&self, uid: u32) -> fdo::Result<OwnedObjectPath> {
        if uid == self.id.uid {
            Ok(user_path(uid))
        } else {
            Err(fdo::Error::Failed(format!("No user '{uid}' known")))
        }
    }
    #[zbus(name = "GetUserByPID")]
    fn get_user_by_pid(&self, _pid: u32) -> OwnedObjectPath {
        user_path(self.id.uid)
    }
    /// `a(susso)`: id, uid, user, seat, object path.
    fn list_sessions(&self) -> Vec<(String, u32, String, String, OwnedObjectPath)> {
        vec![(
            SESSION_ID.into(),
            self.id.uid,
            self.id.user.clone(),
            SEAT.into(),
            session_path(),
        )]
    }
    /// `a(sussussbto)`: legacy session fields, leader, class, TTY, idle and its monotonic timestamp,
    /// then the object path.
    fn list_sessions_ex(&self) -> Vec<SessionRow> {
        let h = hints(&self.hints);
        vec![(
            SESSION_ID.into(),
            self.id.uid,
            self.id.user.clone(),
            SEAT.into(),
            self.id.leader,
            SESSION_CLASS.into(),
            SESSION_TTY.into(),
            h.idle,
            h.idle_since_monotonic,
            session_path(),
        )]
    }
    fn list_seats(&self) -> Vec<(String, OwnedObjectPath)> {
        vec![(SEAT.into(), seat_path())]
    }
    fn list_users(&self) -> Vec<(u32, String, OwnedObjectPath)> {
        vec![(self.id.uid, self.id.user.clone(), user_path(self.id.uid))]
    }
    fn list_inhibitors(&self) -> Vec<InhibitorRow> {
        // Inhibit hands out a compatibility fd but doesn't establish an active lock.
        Vec::new()
    }
    /// An fd whose lifetime is the lock. Nothing here ever suspends or shuts down, so the lock is
    /// vacuous: hand out the read end of a pipe whose write end is already closed.
    fn inhibit(&self, _what: &str, _who: &str, _why: &str, _mode: &str) -> fdo::Result<OwnedFd> {
        let (r, _w) = rustix::pipe::pipe().map_err(|e| fdo::Error::Failed(e.to_string()))?;
        Ok(OwnedFd::from(r))
    }
    fn activate_session(&self, _id: &str) {}
    fn lock_session(&self, _id: &str) {}
    fn unlock_session(&self, _id: &str) {}
    fn lock_sessions(&self) {}
    fn unlock_sessions(&self) {}
    fn terminate_session(&self, _id: &str) -> fdo::Result<()> {
        Err(not_supported("TerminateSession"))
    }
    fn terminate_user(&self, _uid: u32) -> fdo::Result<()> {
        Err(not_supported("TerminateUser"))
    }
    fn terminate_seat(&self, _id: &str) -> fdo::Result<()> {
        Err(not_supported("TerminateSeat"))
    }
    fn kill_session(&self, _id: &str, _whom: &str, _signal: i32) -> fdo::Result<()> {
        Err(not_supported("KillSession"))
    }
    fn kill_user(&self, _uid: u32, _signal: i32) -> fdo::Result<()> {
        Err(not_supported("KillUser"))
    }
    fn set_user_linger(&self, _uid: u32, _enable: bool, _interactive: bool) -> fdo::Result<()> {
        Err(not_supported("SetUserLinger"))
    }
    fn attach_device(&self, _seat: &str, _sysfs_path: &str, _interactive: bool) -> fdo::Result<()> {
        Err(not_supported("AttachDevice"))
    }
    fn flush_devices(&self, _interactive: bool) -> fdo::Result<()> {
        Err(not_supported("FlushDevices"))
    }
    fn power_off(&self, _interactive: bool) -> fdo::Result<()> {
        Err(not_supported("PowerOff"))
    }
    fn reboot(&self, _interactive: bool) -> fdo::Result<()> {
        Err(not_supported("Reboot"))
    }
    fn suspend(&self, _interactive: bool) -> fdo::Result<()> {
        Err(not_supported("Suspend"))
    }
    fn hibernate(&self, _interactive: bool) -> fdo::Result<()> {
        Err(not_supported("Hibernate"))
    }
    fn can_power_off(&self) -> &'static str {
        "na"
    }
    fn can_reboot(&self) -> &'static str {
        "na"
    }
    fn can_suspend(&self) -> &'static str {
        "na"
    }
    fn can_hibernate(&self) -> &'static str {
        "na"
    }
    fn can_hybrid_sleep(&self) -> &'static str {
        "na"
    }
    fn can_suspend_then_hibernate(&self) -> &'static str {
        "na"
    }
    #[zbus(property, name = "NAutoVTs")]
    fn n_auto_vts(&self) -> u32 {
        0
    }
    #[zbus(property)]
    fn idle_hint(&self) -> bool {
        hints(&self.hints).idle
    }
    #[zbus(property)]
    fn block_inhibited(&self) -> &'static str {
        ""
    }
    #[zbus(property)]
    fn delay_inhibited(&self) -> &'static str {
        ""
    }
    #[zbus(property)]
    fn preparing_for_shutdown(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn preparing_for_sleep(&self) -> bool {
        false
    }
}

struct Session {
    id: Identity,
    hints: SharedHints,
}

#[zbus::interface(name = "org.freedesktop.login1.Session")]
impl Session {
    fn activate(&self) {}
    fn lock(&self) {}
    fn unlock(&self) {}
    fn terminate(&self) -> fdo::Result<()> {
        Err(not_supported("Terminate"))
    }
    async fn set_idle_hint(&self, idle: bool, #[zbus(connection)] conn: &zbus::Connection) {
        let now = (
            usec(rustix::time::ClockId::Realtime),
            usec(rustix::time::ClockId::Monotonic),
        );
        let changed = self
            .hints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_idle(idle, now);
        if changed {
            announce_idle(conn, self.id.uid).await;
        }
    }
    async fn set_locked_hint(
        &self,
        locked: bool,
        #[zbus(signal_emitter)] e: zbus::object_server::SignalEmitter<'_>,
    ) {
        let changed = {
            let mut h = self
                .hints
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::replace(&mut h.locked, locked) != locked
        };
        if changed {
            let _ = self.locked_hint_changed(&e).await;
        }
    }
    fn set_type(&self, _t: &str) {}
    fn set_display(&self, _d: &str) {}
    fn take_control(&self, _force: bool) {}
    fn release_control(&self) {}
    /// Device access needs the real logind (and a kernel DRM/input device): refused, so a native
    /// mutter backend fails cleanly. Headless and nested backends do not call this.
    fn take_device(&self, _major: u32, _minor: u32) -> fdo::Result<(OwnedFd, bool)> {
        Err(not_supported("TakeDevice"))
    }
    fn release_device(&self, _major: u32, _minor: u32) {}
    fn pause_device_complete(&self, _major: u32, _minor: u32) {}
    fn set_brightness(&self, _subsystem: &str, _name: &str, _brightness: u32) -> fdo::Result<()> {
        Err(not_supported("SetBrightness"))
    }
    #[zbus(property)]
    fn id(&self) -> &'static str {
        SESSION_ID
    }
    #[zbus(property)]
    fn user(&self) -> (u32, OwnedObjectPath) {
        (self.id.uid, user_path(self.id.uid))
    }
    #[zbus(property)]
    fn name(&self) -> String {
        self.id.user.clone()
    }
    #[zbus(property)]
    fn timestamp(&self) -> u64 {
        self.id.started_usec
    }
    #[zbus(property)]
    fn timestamp_monotonic(&self) -> u64 {
        0
    }
    #[zbus(property, name = "VTNr")]
    fn vtnr(&self) -> u32 {
        0
    }
    #[zbus(property)]
    fn seat(&self) -> (String, OwnedObjectPath) {
        (SEAT.into(), seat_path())
    }
    #[zbus(property)]
    fn display(&self) -> &'static str {
        ""
    }
    #[zbus(property)]
    fn remote(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn remote_host(&self) -> &'static str {
        ""
    }
    #[zbus(property)]
    fn remote_user(&self) -> &'static str {
        ""
    }
    #[zbus(property)]
    fn service(&self) -> &'static str {
        "droidc"
    }
    #[zbus(property)]
    fn desktop(&self) -> String {
        self.id.desktop.clone()
    }
    #[zbus(property)]
    fn scope(&self) -> String {
        format!("session-{SESSION_ID}.scope")
    }
    #[zbus(property)]
    fn leader(&self) -> u32 {
        self.id.leader
    }
    #[zbus(property)]
    fn audit(&self) -> u32 {
        0
    }
    #[zbus(property, name = "Type")]
    fn type_(&self) -> &'static str {
        "wayland"
    }
    #[zbus(property)]
    fn class(&self) -> &'static str {
        SESSION_CLASS
    }
    #[zbus(property)]
    fn active(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn state(&self) -> &'static str {
        "active"
    }
    #[zbus(property)]
    fn idle_hint(&self) -> bool {
        hints(&self.hints).idle
    }
    #[zbus(property)]
    fn idle_since_hint(&self) -> u64 {
        hints(&self.hints).idle_since
    }
    #[zbus(property)]
    fn idle_since_hint_monotonic(&self) -> u64 {
        hints(&self.hints).idle_since_monotonic
    }
    #[zbus(property)]
    fn locked_hint(&self) -> bool {
        hints(&self.hints).locked
    }
    #[zbus(property, name = "TTY")]
    fn tty(&self) -> &'static str {
        SESSION_TTY
    }
}

struct Seat {
    hints: SharedHints,
}

#[zbus::interface(name = "org.freedesktop.login1.Seat")]
impl Seat {
    fn activate_session(&self, _id: &str) {}
    fn switch_to(&self, _vt: u32) -> fdo::Result<()> {
        Err(not_supported("SwitchTo"))
    }
    #[zbus(property)]
    fn id(&self) -> &'static str {
        SEAT
    }
    #[zbus(property)]
    fn active_session(&self) -> (String, OwnedObjectPath) {
        (SESSION_ID.into(), session_path())
    }
    #[zbus(property)]
    fn sessions(&self) -> Vec<(String, OwnedObjectPath)> {
        vec![(SESSION_ID.into(), session_path())]
    }
    #[zbus(property)]
    fn can_graphical(&self) -> bool {
        true
    }
    #[zbus(property, name = "CanTTY")]
    fn can_tty(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn can_multi_session(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn idle_hint(&self) -> bool {
        hints(&self.hints).idle
    }
}

struct User {
    id: Identity,
    hints: SharedHints,
}

#[zbus::interface(name = "org.freedesktop.login1.User")]
impl User {
    #[zbus(property, name = "UID")]
    fn uid(&self) -> u32 {
        self.id.uid
    }
    #[zbus(property, name = "GID")]
    fn gid(&self) -> u32 {
        self.id.gid
    }
    #[zbus(property)]
    fn name(&self) -> String {
        self.id.user.clone()
    }
    #[zbus(property)]
    fn state(&self) -> &'static str {
        "active"
    }
    #[zbus(property)]
    fn sessions(&self) -> Vec<(String, OwnedObjectPath)> {
        vec![(SESSION_ID.into(), session_path())]
    }
    #[zbus(property)]
    fn display(&self) -> (String, OwnedObjectPath) {
        (SESSION_ID.into(), session_path())
    }
    #[zbus(property)]
    fn service(&self) -> String {
        format!("user@{}.service", self.id.uid)
    }
    #[zbus(property)]
    fn slice(&self) -> String {
        format!("user-{}.slice", self.id.uid)
    }
    #[zbus(property)]
    fn runtime_path(&self) -> String {
        format!("/run/user/{}", self.id.uid)
    }
    #[zbus(property)]
    fn idle_hint(&self) -> bool {
        hints(&self.hints).idle
    }
}

/// The `/run/systemd/{sessions,seats,users}` files libsystemd reads directly.
pub fn write_state(run: &Path, id: &Identity) -> std::io::Result<()> {
    let put = |rel: &str, body: String| -> std::io::Result<()> {
        let p: PathBuf = run.join("systemd").join(rel);
        fs::create_dir_all(p.parent().unwrap())?;
        fs::write(p, body)
    };
    put(
        &format!("sessions/{SESSION_ID}"),
        format!(
            "# This is private data. Do not parse.\nUID={uid}\nUSER={user}\nACTIVE=1\nIS_DISPLAY=1\n\
             STATE=active\nREMOTE=0\nSERVICE=droidc\nDESKTOP={desk}\nTYPE=wayland\nCLASS=user\n\
             SCOPE=session-{SESSION_ID}.scope\nSEAT={SEAT}\nLEADER={leader}\n",
            uid = id.uid,
            user = id.user,
            desk = id.desktop,
            leader = id.leader
        ),
    )?;
    put(
        &format!("seats/{SEAT}"),
        format!(
            "# This is private data. Do not parse.\nIS_SEAT0=1\nCAN_MULTI_SESSION=0\nCAN_TTY=0\n\
             CAN_GRAPHICAL=1\nACTIVE={SESSION_ID}\nACTIVE_UID={}\nSESSIONS={SESSION_ID}\nUIDS={}\n",
            id.uid, id.uid
        ),
    )?;
    put(
        &format!("users/{}", id.uid),
        format!(
            "# This is private data. Do not parse.\nNAME={}\nSTATE=active\nRUNTIME=/run/user/{}\n\
             SLICE=user-{}.slice\nDISPLAY={SESSION_ID}\nSERVICE=user@{}.service\nREALTIME=0\n\
             MONOTONIC=0\nSESSIONS={SESSION_ID}\nSEATS={SEAT}\nONLINE_SESSIONS={SESSION_ID}\n\
             ACTIVE_SESSIONS={SESSION_ID}\n",
            id.user, id.uid, id.uid, id.uid
        ),
    )
}

/// Claims `org.freedesktop.login1` on the bus at `address` and returns the live connection.
/// Fails with [`Error`] kind `locked` when a login1 already owns the name.
pub fn serve(address: &str, id: Identity) -> Result<zbus::blocking::Connection> {
    let ctx = |e: zbus::Error| Error::internal(format!("login1: {e}"));
    let h = SharedHints::default();
    let conn = zbus::blocking::connection::Builder::address(address)
        .map_err(ctx)?
        .serve_at(
            MANAGER_PATH,
            Manager {
                id: id.clone(),
                hints: h.clone(),
            },
        )
        .map_err(ctx)?
        .serve_at(
            session_path(),
            Session {
                id: id.clone(),
                hints: h.clone(),
            },
        )
        .map_err(ctx)?
        .serve_at(seat_path(), Seat { hints: h.clone() })
        .map_err(ctx)?
        .serve_at(
            user_path(id.uid),
            User {
                id: id.clone(),
                hints: h,
            },
        )
        .map_err(ctx)?
        .build()
        .map_err(ctx)?;
    let os = conn.object_server();
    use crate::dbus_properties::cover;
    cover::<Manager, _>(&os, MANAGER_PATH).map_err(ctx)?;
    cover::<Session, _>(&os, session_path()).map_err(ctx)?;
    cover::<Seat, _>(&os, seat_path()).map_err(ctx)?;
    cover::<User, _>(&os, user_path(id.uid)).map_err(ctx)?;
    drop(os);
    // Never take the name from a real logind (or another stub), and never let one take ours.
    use zbus::fdo::RequestNameFlags as F;
    match conn.request_name_with_flags(NAME, F::DoNotQueue.into()) {
        Ok(fdo::RequestNameReply::PrimaryOwner) => Ok(conn),
        Ok(_) | Err(zbus::Error::NameTaken) => Err(Error::new(
            crate::error::ErrorKind::Locked,
            format!("{NAME} is already owned"),
        )),
        Err(e) => Err(ctx(e)),
    }
}

/// Android's lock and screen state as the session's hints, through the login1 on `conn` (this stand-in or
/// a real logind, which lets the session's owner set both): locked while the keyguard shows, idle while
/// locked or the screen is off.
pub fn set_hints(conn: &zbus::blocking::Connection, locked: bool, screen_on: bool) -> Result<()> {
    let ctx = |e: zbus::Error| Error::internal(format!("login1: {e}"));
    let session: OwnedObjectPath = conn
        .call_method(
            Some(NAME),
            MANAGER_PATH,
            Some("org.freedesktop.login1.Manager"),
            "GetSession",
            &("auto",),
        )
        .map_err(ctx)?
        .body()
        .deserialize()
        .map_err(ctx)?;
    let iface = Some("org.freedesktop.login1.Session");
    conn.call_method(Some(NAME), &session, iface, "SetLockedHint", &(locked,))
        .map_err(ctx)?;
    conn.call_method(
        Some(NAME),
        &session,
        iface,
        "SetIdleHint",
        &(locked || !screen_on,),
    )
    .map_err(ctx)?;
    Ok(())
}

/// `droidc login1`: serve on `$DBUS_SYSTEM_BUS_ADDRESS` until killed.
pub fn run() -> Result<i32> {
    let address = std::env::var("DBUS_SYSTEM_BUS_ADDRESS")
        .ok()
        .filter(|a| !a.is_empty())
        .ok_or_else(|| Error::invalid("DBUS_SYSTEM_BUS_ADDRESS is not set"))?;
    let id = Identity::current();
    if let Err(e) = write_state(Path::new("/run"), &id) {
        eprintln!("warn: login1: cannot write /run/systemd state: {e}");
    }
    let _conn = match serve(&address, id) {
        Ok(c) => c,
        Err(e) if e.kind == crate::error::ErrorKind::Locked => {
            eprintln!("droidc login1: {e}; leaving the existing service in charge");
            return Ok(0);
        }
        Err(e) => return Err(e).context("login1"),
    };
    loop {
        std::thread::park();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    fn id() -> Identity {
        Identity {
            uid: 1000,
            gid: 1000,
            user: "kepler".into(),
            leader: 42,
            desktop: "GNOME".into(),
            started_usec: 1,
        }
    }

    #[test]
    fn paths_follow_systemd_escaping() {
        assert_eq!(
            session_path().as_str(),
            "/org/freedesktop/login1/session/_31"
        );
        assert_eq!(
            user_path(1000).as_str(),
            "/org/freedesktop/login1/user/_1000"
        );
        assert_eq!(seat_path().as_str(), "/org/freedesktop/login1/seat/seat0");
    }

    #[test]
    fn state_files_are_written() {
        let d = tempfile::tempdir().unwrap();
        write_state(d.path(), &id()).unwrap();
        let s = fs::read_to_string(d.path().join("systemd/sessions/1")).unwrap();
        assert!(s.contains("UID=1000") && s.contains("TYPE=wayland") && s.contains("SEAT=seat0"));
        assert!(fs::read_to_string(d.path().join("systemd/users/1000"))
            .unwrap()
            .contains("STATE=active"));
        assert!(fs::read_to_string(d.path().join("systemd/seats/seat0"))
            .unwrap()
            .contains("CAN_GRAPHICAL=1"));
    }

    #[test]
    fn user_name_comes_from_passwd() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("passwd");
        fs::write(
            &p,
            "root:x:0:0::/root:/bin/sh\nselkie:x:10123:10123::/root:/bin/sh\n",
        )
        .unwrap();
        assert_eq!(user_name(10123, &p).as_deref(), Some("selkie"));
        assert_eq!(user_name(7, &p), None);
    }

    /// Serve on a private dbus-daemon and call it the way gnome-session and mutter do.
    #[test]
    fn answers_the_calls_gnome_makes() {
        if which("dbus-daemon").is_none() {
            eprintln!("skipping: no dbus-daemon");
            return;
        }
        // supervise's tests reap any child (waitpid(-1)); keep our bus and clients ours to wait for.
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("bus");
        let mut bus = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .arg(format!("--address=unix:path={}", sock.display()))
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut addr = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(bus.stdout.take().unwrap()),
            &mut addr,
        )
        .unwrap();
        let addr = addr.trim().to_string();
        let _server = serve(&addr, id()).unwrap();
        // a second login1 does not take the name over
        assert_eq!(
            serve(&addr, id()).unwrap_err().kind,
            crate::error::ErrorKind::Locked
        );

        let c = zbus::blocking::connection::Builder::address(addr.as_str())
            .unwrap()
            .build()
            .unwrap();
        let m = "org.freedesktop.login1.Manager";
        let s: OwnedObjectPath = call(&c, MANAGER_PATH, m, "GetSession", &("auto",))
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        assert_eq!(s.as_str(), "/org/freedesktop/login1/session/_31");
        assert!(call(&c, MANAGER_PATH, m, "GetSession", &("nope",)).is_err());
        for (method, expected) in [
            ("GetSessionByPID", s.clone()),
            ("GetUserByPID", user_path(1000)),
        ] {
            let result: OwnedObjectPath = call(&c, MANAGER_PATH, m, method, &(42u32,))
                .unwrap()
                .body()
                .deserialize()
                .unwrap();
            assert_eq!(result, expected);
        }
        assert_unsupported(&c, "TerminateSession", &("1",));
        assert_unsupported(&c, "TerminateUser", &(1000u32,));
        assert_unsupported(&c, "TerminateSeat", &("seat0",));
        assert_unsupported(&c, "KillSession", &("1", "all", 15i32));
        assert_unsupported(&c, "KillUser", &(1000u32, 15i32));
        assert_unsupported(&c, "SetUserLinger", &(1000u32, true, false));
        assert_unsupported(
            &c,
            "AttachDevice",
            &("seat0", "/sys/devices/example", false),
        );
        assert_unsupported(&c, "FlushDevices", &(false,));
        let (cs,): (String,) = call(&c, MANAGER_PATH, m, "CanSuspend", &())
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        let _ = cs;
        call(
            &c,
            MANAGER_PATH,
            m,
            "Inhibit",
            &("sleep", "gsd", "x", "delay"),
        )
        .unwrap();
        let inhibitors = call(&c, MANAGER_PATH, m, "ListInhibitors", &()).unwrap();
        assert_eq!(inhibitors.body().signature().to_string(), "a(ssssuu)");
        assert!(inhibitors
            .body()
            .deserialize::<Vec<InhibitorRow>>()
            .unwrap()
            .is_empty());
        assert!(call(&c, MANAGER_PATH, m, "Suspend", &(true,)).is_err());
        let sess = "org.freedesktop.login1.Session";
        let get = |name: &str| -> zbus::zvariant::OwnedValue {
            let r = c
                .call_method(
                    Some(NAME),
                    "/org/freedesktop/login1/session/_31",
                    Some("org.freedesktop.DBus.Properties"),
                    "Get",
                    &(sess, name),
                )
                .unwrap();
            let v: zbus::zvariant::OwnedValue = r.body().deserialize().unwrap();
            v
        };
        assert_eq!(String::try_from(get("Type")).unwrap(), "wayland");
        assert!(bool::try_from(get("Active")).unwrap());
        // Lock and idle hints are kept as set (host-link passes Android's state on this way).
        assert!(!bool::try_from(get("LockedHint")).unwrap());
        let session = "/org/freedesktop/login1/session/_31";
        call(&c, session, sess, "SetLockedHint", &(true,)).unwrap();
        call(&c, session, sess, "SetIdleHint", &(true,)).unwrap();
        assert!(bool::try_from(get("LockedHint")).unwrap());
        assert!(bool::try_from(get("IdleHint")).unwrap());
        assert!(u64::try_from(get("IdleSinceHint")).unwrap() > 0);
        let ex = call(&c, MANAGER_PATH, m, "ListSessionsEx", &()).unwrap();
        assert_eq!(ex.body().signature().to_string(), "a(sussussbto)");
        let rows: Vec<SessionRow> = ex.body().deserialize().unwrap();
        let idle_since = u64::try_from(get("IdleSinceHintMonotonic")).unwrap();
        assert!(idle_since > 0);
        assert_eq!(
            rows,
            vec![(
                "1".into(),
                1000,
                "kepler".into(),
                "seat0".into(),
                42,
                "user".into(),
                String::new(),
                true,
                idle_since,
                s,
            )]
        );
        let idle = |path: &str, iface: &str| -> bool {
            let r = c
                .call_method(
                    Some(NAME),
                    path,
                    Some("org.freedesktop.DBus.Properties"),
                    "Get",
                    &(iface, "IdleHint"),
                )
                .unwrap();
            let v: zbus::zvariant::OwnedValue = r.body().deserialize().unwrap();
            bool::try_from(v).unwrap()
        };
        assert!(idle(MANAGER_PATH, m));
        assert!(idle(
            "/org/freedesktop/login1/seat/seat0",
            "org.freedesktop.login1.Seat"
        ));
        assert!(idle(
            "/org/freedesktop/login1/user/_1000",
            "org.freedesktop.login1.User"
        ));
        call(&c, session, sess, "SetLockedHint", &(false,)).unwrap();
        call(&c, session, sess, "SetIdleHint", &(false,)).unwrap();
        assert!(!bool::try_from(get("LockedHint")).unwrap());
        assert!(!idle(MANAGER_PATH, m));
        // What host-link sends for Android's keyguard and screen.
        set_hints(&c, true, true).unwrap();
        assert!(bool::try_from(get("LockedHint")).unwrap());
        assert!(idle(MANAGER_PATH, m), "locked is idle");
        set_hints(&c, false, false).unwrap();
        assert!(!bool::try_from(get("LockedHint")).unwrap());
        assert!(idle(MANAGER_PATH, m), "a dark screen is idle");
        set_hints(&c, false, true).unwrap();
        assert!(!idle(MANAGER_PATH, m));
        assert!(call(
            &c,
            "/org/freedesktop/login1/session/_31",
            sess,
            "TakeDevice",
            &(226u32, 0u32)
        )
        .is_err());
        // sd-bus clients such as loginctl read every property at once, naming no interface.
        let props = "org.freedesktop.DBus.Properties";
        let all = |path: &str, iface: &str| {
            call(&c, path, props, "GetAll", &(iface,)).map(|r| {
                r.body()
                    .deserialize::<std::collections::HashMap<String, zbus::zvariant::OwnedValue>>()
                    .unwrap()
            })
        };
        let everything = all(session, "").unwrap();
        assert_eq!(
            String::try_from(everything["Type"].clone()).unwrap(),
            "wayland"
        );
        assert_eq!(everything, all(session, sess).unwrap());
        assert!(all(MANAGER_PATH, "").unwrap().contains_key("IdleHint"));
        assert!(all(user_path(1000).as_str(), "")
            .unwrap()
            .contains_key("UID"));
        assert!(all(seat_path().as_str(), "")
            .unwrap()
            .contains_key("CanGraphical"));
        // A named interface answers as before: only its own, nothing for the standard ones, and an
        // error for one the object doesn't have.
        assert!(!all(session, sess).unwrap().contains_key("NAutoVTs"));
        assert!(all(session, "org.freedesktop.DBus.Peer")
            .unwrap()
            .is_empty());
        assert!(all(session, m).is_err());
        let v: zbus::zvariant::OwnedValue = call(&c, session, props, "Get", &("", "Type"))
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        assert_eq!(String::try_from(v).unwrap(), "wayland");
        assert!(call(&c, session, props, "Get", &(sess, "Nope")).is_err());
        let ro = zbus::zvariant::Value::from(false);
        assert!(call(&c, session, props, "Set", &("", "Active", &ro)).is_err());
        assert_client(
            &addr,
            "loginctl",
            &["list-sessions", "--no-legend"],
            "kepler",
        );
        assert_client(&addr, "loginctl", &["show-session", "1"], "Id=1");
        assert_client(&addr, "loginctl", &["show-user", "1000"], "Name=kepler");
        assert_client(&addr, "loginctl", &["show-seat", "seat0"], "Id=seat0");
        assert_client(&addr, "systemd-inhibit", &["--list"], "No inhibitors.");
        let _ = bus.kill();
        let _ = bus.wait();
    }

    fn assert_client(addr: &str, client: &str, args: &[&str], expected: &str) {
        let Some(binary) = which(client) else {
            eprintln!("skipping: no {client}");
            return;
        };
        let o = Command::new(binary)
            .args(args)
            .env("DBUS_SYSTEM_BUS_ADDRESS", addr)
            .env("LC_ALL", "C")
            .output()
            .unwrap();
        let (out, err) = (
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr),
        );
        assert!(o.status.success(), "{client} {args:?}: {err}");
        assert!(out.contains(expected), "{client} {args:?}: {out}");
        assert!(!err.contains("Failed"), "{client} {args:?}: {err}");
    }

    #[test]
    fn idle_changes_are_stamped_once() {
        let mut h = Hints::default();
        assert!(!h.set_idle(false, (5, 6)));
        assert_eq!(h.idle_since, 0);
        assert!(h.set_idle(true, (10, 20)));
        assert!(!h.set_idle(true, (11, 21)));
        assert_eq!((h.idle_since, h.idle_since_monotonic), (10, 20));
        assert!(h.set_idle(false, (30, 40)));
        assert_eq!(h.idle_since, 30);
    }

    fn call<B>(
        c: &zbus::blocking::Connection,
        path: &str,
        iface: &str,
        method: &str,
        body: &B,
    ) -> zbus::Result<zbus::Message>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        c.call_method(Some(NAME), path, Some(iface), method, body)
    }

    fn assert_unsupported<B>(c: &zbus::blocking::Connection, method: &str, args: &B)
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let reply = call(
            c,
            MANAGER_PATH,
            "org.freedesktop.login1.Manager",
            method,
            args,
        );
        assert!(
            matches!(reply, Err(zbus::Error::MethodError(ref name, Some(ref message), _))
                if name.as_str() == "org.freedesktop.DBus.Error.NotSupported" && message.starts_with(method)),
            "{method}: {reply:?}"
        );
    }

    fn which(name: &str) -> Option<PathBuf> {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|d| d.join(name))
            .find(|p| p.is_file())
    }
}
