//! `droidc bridge`: shows a headless session compositor on the host compositor.
//!
//! For `screencast` sessions (see `session.rs`). The session compositor runs headless with a
//! virtual monitor and exposes Mutter's ScreenCast and RemoteDesktop D-Bus API (gnome-shell does;
//! any compositor implementing the API works). The bridge:
//!
//! 1. creates a RemoteDesktop session and a ScreenCast session linked to it, records the monitor
//!    and waits for its PipeWire node, then presses and releases Shift so the seat has a
//!    keyboard before the first key (see [`keyboard_priming`]);
//! 2. reads BGRx frames from `gst-launch-1.0 pipewiresrc` (the image's own PipeWire client: a
//!    static binary can't load libpipewire), linked with `pw-link` or droidc's native PipeWire client;
//! 3. presents them as one fullscreen `xdg_toplevel` through `wl_shm` on the host compositor
//!    (`$WAYLAND_DISPLAY`), and sends the toplevel's pointer, touch and keyboard input back
//!    through RemoteDesktop.
//!
//! It also joins the session's clipboard to the host's (see [`clipboard`]), and types what the
//! host's input method commits into the session (see [`text_input`]).
//!
//! `--dump-frame <png>` writes one frame and exits, with no Wayland connection (used by CI).
//!
//! `--scale <s>` sets the monitor's scale (the closest one Mutter supports), unless the user's
//! own display settings (`monitors.xml`) already cover this monitor and size.
//!
//! Which monitor it records:
//!
//! - With `--connector`, or when the session compositor already has a monitor (one started with
//!   `--virtual-monitor WxH`), it records that monitor. Its size is fixed, so when the window
//!   changes size (the device turns) the frames are scaled to fit and input is scaled back.
//! - When the session compositor has no monitor at all (`gnome-shell --headless` alone), it asks
//!   for a virtual monitor (`RecordVirtual`) the size of the window, each side rounded down to a
//!   multiple of [`SIZE_STEP`] (see [`virtual_size`]). Mutter sizes that monitor to the stream, so
//!   when the window changes size the bridge restarts the stream at the new size and Mutter
//!   resizes the monitor in place: the session follows the device as it turns, keeps its scale,
//!   and nothing restarts. Pointer and touch positions are divided by that scale on the way in
//!   (see `pixels_per_input_unit`).
//!
//! Mutter stops a monitor stream when the monitor's logical size changes, as it does when the
//! scale changes with fractional scaling on (GNOME Settings > Displays). The bridge then records
//! the monitor again in the same window, so changing the scale does not end the session.

mod clipboard;
mod pipewire;
mod text_input;

use crate::error::{Error, Result};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_surface, wl_touch,
};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

const SCREEN_CAST: &str = "org.gnome.Mutter.ScreenCast";
const REMOTE_DESKTOP: &str = "org.gnome.Mutter.RemoteDesktop";
const RD_SESSION: &str = "org.gnome.Mutter.RemoteDesktop.Session";
const SC_SESSION: &str = "org.gnome.Mutter.ScreenCast.Session";
const SC_STREAM: &str = "org.gnome.Mutter.ScreenCast.Stream";
const DISPLAY_CONFIG: &str = "org.gnome.Mutter.DisplayConfig";
const DISPLAY_CONFIG_PATH: &str = "/org/gnome/Mutter/DisplayConfig";
/// evdev `KEY_LEFTSHIFT`, the key [`keyboard_priming`] presses and releases.
const PRIME_KEY: u32 = 42;

/// The key events the bridge sends as soon as its RemoteDesktop session starts.
///
/// Mutter makes a session's virtual input devices lazily, on the first event of each kind, and
/// the seat advertises `wl_seat.capabilities: keyboard` only while that device exists. Until then
/// a fresh session has no keyboard, so wl-clipboard (`wl-copy`, `wl-paste`, editors' clipboard
/// providers) refuses to run ("This seat has no keyboard"), and apps that only look at the seat
/// once at start-up never get one. A lone Shift press and release types nothing.
///
/// The pointer is left alone: a pointer event would show the cursor on a touch-only session.
fn keyboard_priming() -> [(u32, bool); 2] {
    [(PRIME_KEY, true), (PRIME_KEY, false)]
}

/// A virtual monitor's sides are a multiple of this. Mutter offers a fractional scale only where
/// the monitor's logical size comes out in whole pixels on both sides, so a 1920x1600 monitor
/// gets no 150% (1600 / 1.5 is not whole) and 1080x1857 no 200%. With both sides a multiple of 12,
/// 133%, 150%, 200%, 300% and 400% always come out whole. The few pixels left over stay outside
/// the buffer: the window is up to 11 pixels larger on each side than what the bridge draws.
pub const SIZE_STEP: u32 = 12;

/// The size of a virtual monitor for a `width`x`height` window: each side rounded down to
/// [`SIZE_STEP`] (a side shorter than that is kept).
pub fn virtual_size(width: u32, height: u32) -> (u32, u32) {
    let step = |v: u32| if v >= SIZE_STEP { v - v % SIZE_STEP } else { v };
    (step(width), step(height))
}

/// How often the bridge checks that its stream is still there.
const CHECK_EVERY: Duration = Duration::from_secs(2);
/// Re-recording more often than this many times a minute ends the bridge instead.
const MAX_RESTARTS_PER_MINUTE: usize = 5;
/// How long after Mutter's monitors change the bridge reports what the stream did meanwhile.
const REPORT_AFTER_CHANGE: Duration = Duration::from_secs(3);
/// With no frame from gst this long after Mutter's monitors change, the bridge logs the
/// PipeWire state of the stream (see [`stream_report`]): it tells a stream Mutter paused or
/// renegotiated apart from one that just has nothing new to draw.
const STALL_AFTER_CHANGE: Duration = Duration::from_secs(10);
/// How long after Mutter's monitors last changed the bridge starts a fresh capture of a
/// virtual monitor, so Mutter's own renegotiation of the stream is done by then.
///
/// A pipewiresrc that has been through format changes stops handing Mutter's buffers back
/// once they have all been used (PipeWire issue 1701): Mutter then logs "Couldn't dequeue a
/// buffer" on every frame and the picture freezes, which is what a second scale change in one
/// session did (#204). A capture started after the change negotiates the new format from the
/// start, so it never renegotiates.
const RECAPTURE_AFTER_CHANGE: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone)]
pub struct Opts {
    pub width: u32,
    pub height: u32,
    /// Monitor to record (`Meta-0` is the first `--virtual-monitor` of a headless Mutter). None
    /// records the compositor's first monitor, or a virtual one sized to the window when it has
    /// none.
    pub connector: Option<String>,
    pub dump_frame: Option<PathBuf>,
    /// How long to wait for the session compositor's ScreenCast service.
    pub timeout: Duration,
    /// Monitor scale to set before recording; 0 or less leaves it alone.
    pub scale: f64,
}

fn dbus_err(e: zbus::Error) -> Error {
    Error::internal(format!("D-Bus: {e}"))
}

/// The Mutter sessions behind one recorded monitor.
struct Remote {
    conn: zbus::blocking::Connection,
    rd: OwnedObjectPath,
    stream: OwnedObjectPath,
    node: u32,
    /// The monitor recorded; None for a virtual one until Mutter has made it (see
    /// [`only_connector`]).
    connector: Option<String>,
    /// The session's clipboard signals, until the present loop takes them.
    clip_signals: Mutex<Option<zbus::blocking::MessageIterator>>,
}

/// What [`Remote::open`] records.
#[derive(Debug, Clone, PartialEq)]
enum Target {
    Monitor(String),
    /// A monitor Mutter makes for the stream, sized to what the stream's consumer asks for.
    Virtual,
}

/// The monitor to record: `connector` when given, else the first monitor, else a virtual one.
fn pick_target(connector: Option<&str>, monitors: &[String]) -> Target {
    match (connector, monitors.first()) {
        (Some(c), _) => Target::Monitor(c.to_string()),
        (None, Some(m)) => Target::Monitor(m.clone()),
        (None, None) => Target::Virtual,
    }
}

fn current_state(conn: &zbus::blocking::Connection) -> Result<CurrentState> {
    conn.call_method(
        Some(DISPLAY_CONFIG),
        DISPLAY_CONFIG_PATH,
        Some(DISPLAY_CONFIG),
        "GetCurrentState",
        &(),
    )
    .map_err(dbus_err)?
    .body()
    .deserialize()
    .map_err(dbus_err)
}

/// Connectors of the session compositor's monitors, in Mutter's order.
fn connectors(conn: &zbus::blocking::Connection) -> Result<Vec<String>> {
    Ok(current_state(conn)?
        .1
        .into_iter()
        .map(|(spec, _, _)| spec.0)
        .collect())
}

/// How many of a virtual monitor's pixels make one unit of the input RemoteDesktop takes on its
/// stream. Mutter adds a virtual stream's input coordinates to the monitor's place on the stage
/// unconverted, and in the logical layout mode (1, which is also what an absent `layout-mode`
/// means) the stage is in logical pixels, so that is the monitor's scale. In the physical layout
/// mode (2) the stage is in the monitor's own pixels. None without exactly one logical monitor.
/// (A monitor stream is different: Mutter divides by the scale itself.)
fn pixels_per_input_unit(layout_mode: Option<u32>, scales: &[f64]) -> Option<f64> {
    let &[scale] = scales else {
        return None;
    };
    if layout_mode == Some(2) {
        return Some(1.0);
    }
    (scale > 0.0).then_some(scale)
}

/// [`pixels_per_input_unit`] of the session compositor as it is now.
fn current_input_unit(conn: &zbus::blocking::Connection) -> Option<f64> {
    let (_, _, logical, props) = current_state(conn).ok()?;
    let layout_mode = props.get("layout-mode").and_then(|v| u32::try_from(v).ok());
    let scales: Vec<f64> = logical.iter().map(|l| l.2).collect();
    pixels_per_input_unit(layout_mode, &scales)
}

/// The connector of the compositor's only monitor: the virtual one the bridge asked for.
fn only_connector(conn: &zbus::blocking::Connection) -> Option<String> {
    match connectors(conn).ok()?.as_slice() {
        [c] => Some(c.clone()),
        _ => None,
    }
}

/// Waits up to `timeout` for the session compositor's ScreenCast service.
fn wait_for_screen_cast(conn: &zbus::blocking::Connection, timeout: Duration) -> Result<()> {
    let dbus = zbus::blocking::fdo::DBusProxy::new(conn).map_err(dbus_err)?;
    let deadline = Instant::now() + timeout;
    let name = zbus::names::BusName::try_from(SCREEN_CAST).unwrap();
    while !dbus.name_has_owner(name.clone()).unwrap_or(false) {
        if Instant::now() > deadline {
            return Err(Error::not_found(format!(
                "{SCREEN_CAST} did not appear on the session bus within {timeout:?}"
            )));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(())
}

impl Remote {
    fn open(opts: &Opts) -> Result<Remote> {
        let conn = zbus::blocking::Connection::session().map_err(dbus_err)?;
        wait_for_screen_cast(&conn, opts.timeout)?;
        let call = |dest: &str, path: &str, iface: &str, m: &str, body: &dyn DynBody| {
            body.call(&conn, dest, path, iface, m)
        };
        let rd: OwnedObjectPath = call(
            REMOTE_DESKTOP,
            "/org/gnome/Mutter/RemoteDesktop",
            REMOTE_DESKTOP,
            "CreateSession",
            &(),
        )?
        .body()
        .deserialize()
        .map_err(dbus_err)?;
        let id: OwnedValue = call(
            REMOTE_DESKTOP,
            rd.as_str(),
            "org.freedesktop.DBus.Properties",
            "Get",
            &(RD_SESSION, "SessionId"),
        )?
        .body()
        .deserialize()
        .map_err(dbus_err)?;
        let id: String = id
            .try_into()
            .map_err(|e| Error::internal(format!("SessionId: {e}")))?;
        let mut props: HashMap<&str, Value> = HashMap::new();
        props.insert("remote-desktop-session-id", Value::from(id.as_str()));
        let sc: OwnedObjectPath = call(
            SCREEN_CAST,
            "/org/gnome/Mutter/ScreenCast",
            SCREEN_CAST,
            "CreateSession",
            &(props,),
        )?
        .body()
        .deserialize()
        .map_err(dbus_err)?;
        let mut rec: HashMap<&str, Value> = HashMap::new();
        // 1 = embedded: the cursor is drawn into the frames.
        rec.insert("cursor-mode", Value::from(1u32));
        let target = pick_target(opts.connector.as_deref(), &connectors(&conn)?);
        let reply = match &target {
            Target::Monitor(c) => call(
                SCREEN_CAST,
                sc.as_str(),
                SC_SESSION,
                "RecordMonitor",
                &(c.as_str(), rec),
            )?,
            Target::Virtual => {
                // A platform monitor: GNOME Shell puts its panel, dash and windows on it.
                rec.insert("is-platform", Value::from(true));
                call(
                    SCREEN_CAST,
                    sc.as_str(),
                    SC_SESSION,
                    "RecordVirtual",
                    &(rec,),
                )?
            }
        };
        let stream: OwnedObjectPath = reply.body().deserialize().map_err(dbus_err)?;
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface("org.gnome.Mutter.ScreenCast.Stream")
            .and_then(|b| b.member("PipeWireStreamAdded"))
            .and_then(|b| b.path(stream.as_str()))
            .map_err(dbus_err)?
            .build();
        let mut signals = zbus::blocking::MessageIterator::for_match_rule(rule, &conn, Some(4))
            .map_err(dbus_err)?;
        // Subscribed before Start, so no clipboard signal is missed.
        let clip_signals = clipboard::signal_rule(rd.as_str())
            .and_then(|r| zbus::blocking::MessageIterator::for_match_rule(r, &conn, Some(16)))
            .map_err(|e| eprintln!("bridge: clipboard signals: {e}"))
            .ok();
        call(REMOTE_DESKTOP, rd.as_str(), RD_SESSION, "Start", &())?;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            if let Some(Ok(m)) = signals.next() {
                let _ = tx.send(m.body().deserialize::<u32>());
            }
        });
        let node = rx
            .recv_timeout(Duration::from_secs(30))
            .map_err(|_| Error::internal("no PipeWireStreamAdded for the recorded monitor"))?
            .map_err(dbus_err)?;
        let remote = Remote {
            conn,
            rd,
            stream,
            node,
            connector: match target {
                Target::Monitor(c) => Some(c),
                Target::Virtual => None,
            },
            clip_signals: Mutex::new(clip_signals),
        };
        remote.prime_keyboard();
        remote.enable_clipboard();
        Ok(remote)
    }

    /// Makes Mutter create the session's virtual keyboard now (see [`keyboard_priming`]).
    fn prime_keyboard(&self) {
        for event in keyboard_priming() {
            self.notify("NotifyKeyboardKeycode", &event);
        }
    }

    fn is_virtual(&self) -> bool {
        self.connector.is_none()
    }

    /// What the log calls the recorded monitor.
    fn label(&self) -> &str {
        self.connector.as_deref().unwrap_or("a virtual monitor")
    }

    /// Fire-and-forget input call on the RemoteDesktop session.
    fn notify<B>(&self, method: &str, body: &B)
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let msg = zbus::message::Message::method_call(self.rd.as_str(), method)
            .and_then(|b| b.destination(REMOTE_DESKTOP))
            .and_then(|b| b.interface(RD_SESSION))
            .map(|b| b.with_flags(zbus::message::Flags::NoReplyExpected))
            .and_then(|b| b?.build(body));
        match msg {
            Ok(m) => {
                if let Err(e) = self.conn.send(&m) {
                    eprintln!("bridge: {method}: {e}");
                }
            }
            Err(e) => eprintln!("bridge: {method}: {e}"),
        }
    }

    /// Whether Mutter still has our stream (it drops it when the monitor's logical size changes).
    fn alive(&self) -> bool {
        self.conn
            .call_method(
                Some(SCREEN_CAST),
                self.stream.as_str(),
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(SC_STREAM, "Parameters"),
            )
            .is_ok()
    }

    fn stop(&self) {
        let _ = ().call(
            &self.conn,
            REMOTE_DESKTOP,
            self.rd.as_str(),
            RD_SESSION,
            "Stop",
        );
    }
}

/// Lets the setup calls above take bodies of different types through one closure.
trait DynBody {
    fn call(
        &self,
        c: &zbus::blocking::Connection,
        d: &str,
        p: &str,
        i: &str,
        m: &str,
    ) -> Result<zbus::Message>;
}

impl<T: serde::Serialize + zbus::zvariant::DynamicType> DynBody for T {
    fn call(
        &self,
        c: &zbus::blocking::Connection,
        d: &str,
        p: &str,
        i: &str,
        m: &str,
    ) -> Result<zbus::Message> {
        c.call_method(Some(d), p, Some(i), m, self)
            .map_err(|e| Error::internal(format!("{i}.{m}: {e}")))
    }
}

/// PipeWire node name of our capture stream.
fn capture_name() -> String {
    format!("droidc-bridge-{}", std::process::id())
}

/// `gst-launch-1.0` reading from a pipewiresrc that waits to be linked (see [`spawn_capture`]),
/// with `src` extra source properties, followed by `tail`.
fn gst_argv(src: &[&str], tail: &[String]) -> Vec<String> {
    let mut argv: Vec<String> = [
        "gst-launch-1.0",
        "-q",
        "pipewiresrc",
        "autoconnect=false",
        "always-copy=true",
    ]
    .map(String::from)
    .to_vec();
    argv.push(format!(
        "stream-properties=props,node.name={}",
        capture_name()
    ));
    argv.extend(src.iter().map(|s| s.to_string()));
    argv.push("!".into());
    argv.extend_from_slice(tail);
    argv
}

/// Check the image's capture tools before starting a compositor or ScreenCast session.
pub(crate) fn check_capture_tools() -> Result<()> {
    check_capture_tools_with("gst-launch-1.0", "pw-link")
}

fn check_capture_tools_with(gst: &str, link: &str) -> Result<()> {
    // The deliberately invalid property makes gst parse the element without connecting to
    // PipeWire or waiting for a frame. It distinguishes a missing plugin from a missing tool.
    let output = Command::new(gst)
        .env("LC_ALL", "C")
        .args([
            "-q",
            "pipewiresrc",
            "droidc-probe-invalid=true",
            "!",
            "fakesink",
        ])
        .output()
        .map_err(|e| Error::not_found(format!("gst-launch-1.0: {e}")))?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if output.status.success() || !stderr.contains("no property \"droidc-probe-invalid\"") {
        if stderr.contains("no element \"pipewiresrc\"") {
            return Err(Error::not_found(
                "gst-launch-1.0: missing pipewiresrc plugin",
            ));
        }
        return Err(Error::internal(format!(
            "gst-launch-1.0 pipewiresrc check failed: {}",
            stderr.trim()
        )));
    }
    let output = match Command::new(link).arg("--version").output() {
        Ok(output) => output,
        // Linking does not require the image's tools: the bridge can create the link itself.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::not_found(format!("pw-link: {e}"))),
    };
    if !output.status.success() {
        return Err(Error::internal(format!(
            "pw-link --version failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

/// Forward diagnostics while retaining a bounded tail for errors during linking.
fn capture_stderr(mut stderr: impl Read) -> String {
    const LIMIT: usize = 8192;
    let mut tail = Vec::new();
    let mut buf = [0; 4096];
    while let Ok(n) = stderr.read(&mut buf) {
        if n == 0 {
            break;
        }
        let _ = std::io::stderr().write_all(&buf[..n]);
        tail.extend_from_slice(&buf[..n]);
        if tail.len() > LIMIT {
            tail.drain(..tail.len() - LIMIT);
        }
    }
    String::from_utf8_lossy(&tail).trim().to_string()
}

#[derive(Debug)]
struct GstCapture {
    child: std::process::Child,
    diagnostics: Option<std::thread::JoinHandle<String>>,
    /// The native client's connection owns the link until this capture ends.
    link: Option<pipewire::Link>,
}

impl GstCapture {
    fn finish_diagnostics(&mut self) -> String {
        self.diagnostics
            .take()
            .and_then(|thread| thread.join().ok())
            .unwrap_or_default()
    }

    fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let status = self.child.wait()?;
        self.link = None;
        self.finish_diagnostics();
        Ok(status)
    }

    fn kill(&mut self) -> std::io::Result<()> {
        self.child.kill()
    }
}

/// Whether `pw-link -l` lists a link into our capture stream.
fn capture_linked(program: &str) -> bool {
    Command::new(program)
        .arg("-l")
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|o| has_input_link(&String::from_utf8_lossy(&o.stdout), &capture_name()))
}

/// Whether a `pw-link -l` listing shows a link into one of `node`'s ports.
fn has_input_link(listing: &str, node: &str) -> bool {
    let prefix = format!("{node}:");
    let mut lines = listing.lines().peekable();
    while let Some(line) = lines.next() {
        if line.starts_with(&prefix)
            && lines
                .peek()
                .is_some_and(|n| n.trim_start().starts_with("|<-"))
        {
            return true;
        }
    }
    false
}

/// Starts gst and links the session compositor's stream node with `pw-link`, or directly over
/// PipeWire's native protocol when the image has no `pw-link`. Linking by
/// `target-object` would go through WirePlumber's policy, which does not link a stream to another
/// stream (Mutter's ScreenCast node is `Stream/Output/Video`), so the link is made directly.
fn spawn_capture(node: u32, src: &[&str], tail: &[String], stdout: Stdio) -> Result<GstCapture> {
    spawn_capture_with(node, src, tail, stdout, "gst-launch-1.0", "pw-link")
}

fn spawn_capture_with(
    node: u32,
    src: &[&str],
    tail: &[String],
    stdout: Stdio,
    gst_program: &str,
    link_program: &str,
) -> Result<GstCapture> {
    let argv = gst_argv(src, tail);
    let mut child = Command::new(gst_program)
        .args(&argv[1..])
        .stdout(stdout)
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Error::not_found(format!("{}: {e}", argv[0])))?;
    let stderr = child.stderr.take().expect("piped stderr");
    let mut gst = GstCapture {
        child,
        diagnostics: Some(std::thread::spawn(move || capture_stderr(stderr))),
        link: None,
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(Some(st)) = gst.child.try_wait() {
            // pw-link can report a failure for a link it did make; a short pipeline
            // (`--dump-frame`) may then be done before the next try.
            if st.success() {
                return Ok(gst);
            }
            let detail = gst.finish_diagnostics();
            return Err(Error::internal(format!(
                "gst-launch-1.0 exited with {st} before it was linked{}",
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {detail}")
                }
            )));
        }
        let out = match Command::new(link_program)
            .arg(node.to_string())
            .arg(capture_name())
            .stdout(Stdio::null())
            .output()
        {
            Ok(out) => out,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                match pipewire::Link::connect(
                    node,
                    &capture_name(),
                    deadline.saturating_duration_since(Instant::now()),
                ) {
                    Ok(link) => {
                        gst.link = Some(link);
                        return Ok(gst);
                    }
                    Err(e) => {
                        // Even a failed link may have delivered the last frame of a short capture.
                        if gst
                            .child
                            .try_wait()
                            .is_ok_and(|st| st.is_some_and(|s| s.success()))
                        {
                            return Ok(gst);
                        }
                        let _ = gst.kill();
                        let _ = gst.child.wait();
                        let detail = gst.finish_diagnostics();
                        return Err(Error::internal(format!(
                            "PipeWire link {node} {}: {e}{}",
                            capture_name(),
                            if detail.is_empty() {
                                String::new()
                            } else {
                                format!(": {detail}")
                            }
                        )));
                    }
                }
            }
            Err(e) => {
                let _ = gst.kill();
                let _ = gst.wait();
                return Err(Error::not_found(format!("pw-link: {e}")));
            }
        };
        // For a virtual monitor, Mutter makes the monitor while the link negotiates and pw-link
        // can report a failure for the link it made, then fail every retry: check the link itself.
        if out.status.success() || capture_linked(link_program) {
            return Ok(gst);
        }
        if Instant::now() > deadline {
            let last = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let _ = gst.kill();
            let _ = gst.wait();
            return Err(Error::internal(format!(
                "pw-link {node} {}: {last}",
                capture_name()
            )));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn dump_frame(node: u32, size: Option<(u32, u32)>, out: &std::path::Path) -> Result<i32> {
    let mut tail: Vec<String> = vec!["videoconvert".into(), "!".into()];
    // A virtual monitor takes the size the consumer asks for.
    if let Some((w, h)) = size {
        tail.extend([format!("video/x-raw,width={w},height={h}"), "!".into()]);
    }
    tail.extend(["pngenc", "snapshot=true", "!", "filesink"].map(String::from));
    tail.push(format!("location={}", out.display()));
    // The third frame: the first ones can still be partially drawn.
    let mut gst = spawn_capture(node, &["num-buffers=3"], &tail, Stdio::inherit())?;
    let st = gst
        .wait()
        .map_err(|e| Error::internal(format!("gst-launch-1.0: {e}")))?;
    Ok(st.code().unwrap_or(1))
}

type Props = HashMap<String, OwnedValue>;
type Spec = (String, String, String, String);
/// id, width, height, refresh, preferred scale, supported scales, properties
type Mode = (String, i32, i32, f64, f64, Vec<f64>, Props);
/// x, y, scale, transform, primary, monitors, properties
type Logical = (i32, i32, f64, u32, bool, Vec<Spec>, Props);
type CurrentState = (u32, Vec<(Spec, Vec<Mode>, Props)>, Vec<Logical>, Props);

/// The supported scale closest to `want` (Mutter only takes scales from this list).
fn closest_scale(supported: &[f64], want: f64) -> Option<f64> {
    supported
        .iter()
        .copied()
        .min_by(|a, b| (a - want).abs().total_cmp(&(b - want).abs()))
}

/// Whether the user's saved display settings (`monitors.xml`) have a layout for `connector` at
/// `width`x`height`: Mutter applies those itself, and they win over the bridge's default.
fn has_saved_layout(xml: &str, connector: &str, width: i32, height: i32) -> bool {
    let conn = format!("<connector>{connector}</connector>");
    let (w, h) = (
        format!("<width>{width}</width>"),
        format!("<height>{height}</height>"),
    );
    xml.split("<configuration>")
        .skip(1)
        .any(|c| c.contains(&conn) && c.contains(&w) && c.contains(&h))
}

fn monitors_xml() -> Option<String> {
    let dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    std::fs::read_to_string(dir.join("monitors.xml")).ok()
}

/// Sets `connector` to the supported scale closest to `want`, for this run of the session only
/// (Mutter's "temporary" config: nothing is saved and no confirmation is asked). Leaves the scale
/// alone when it is already not 1, when the user saved a layout for this monitor and size, or
/// when there is more than one monitor. Returns the scale it set.
fn set_scale(conn: &zbus::blocking::Connection, connector: &str, want: f64) -> Result<Option<f64>> {
    let (serial, monitors, logical, _) = current_state(conn)?;
    let [lm] = logical.as_slice() else {
        return Ok(None);
    };
    let Some((spec, modes, _)) = monitors.iter().find(|(s, _, _)| s.0 == connector) else {
        return Err(Error::not_found(format!("no monitor {connector}")));
    };
    if !lm.5.iter().any(|s| s.0 == connector) || (lm.2 - 1.0).abs() > 0.01 {
        return Ok(None);
    }
    let current = |m: &&Mode| {
        m.6.get("is-current")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false)
    };
    let Some(mode) = modes.iter().find(current) else {
        return Ok(None);
    };
    if monitors_xml().is_some_and(|x| has_saved_layout(&x, connector, mode.1, mode.2)) {
        return Ok(None);
    }
    let Some(scale) = closest_scale(&mode.5, want) else {
        return Ok(None);
    };
    if (scale - lm.2).abs() < 0.01 {
        return Ok(None);
    }
    let mons: Vec<(&str, &str, HashMap<&str, Value>)> =
        vec![(spec.0.as_str(), mode.0.as_str(), HashMap::new())];
    // 1 = temporary: applied now, not written to monitors.xml.
    let body = (
        serial,
        1u32,
        vec![(lm.0, lm.1, scale, lm.3, lm.4, mons)],
        HashMap::<&str, Value>::new(),
    );
    conn.call_method(
        Some(DISPLAY_CONFIG),
        DISPLAY_CONFIG_PATH,
        Some(DISPLAY_CONFIG),
        "ApplyMonitorsConfig",
        &body,
    )
    .map_err(dbus_err)?;
    Ok(Some(scale))
}

/// [`set_scale`], logging the outcome.
fn apply_scale(conn: &zbus::blocking::Connection, connector: &str, want: f64) {
    match set_scale(conn, connector, want) {
        Ok(Some(s)) => eprintln!("bridge: set {connector} to scale {s}"),
        Ok(None) => {}
        Err(e) => eprintln!("bridge: could not set the scale: {e}"),
    }
}

pub fn run(opts: &Opts) -> Result<i32> {
    if opts.width == 0 || opts.height == 0 {
        return Err(Error::invalid(
            "bridge needs a non-zero --width and --height",
        ));
    }
    check_capture_tools()?;
    if opts.scale > 0.0 {
        let conn = zbus::blocking::Connection::session().map_err(dbus_err)?;
        wait_for_screen_cast(&conn, opts.timeout)?;
        // A virtual monitor only exists once its stream is linked: `present` scales it then.
        if let Target::Monitor(c) = pick_target(opts.connector.as_deref(), &connectors(&conn)?) {
            apply_scale(&conn, &c, opts.scale);
        }
    }
    let remote = Arc::new(Remote::open(opts)?);
    eprintln!(
        "bridge: recording {} as PipeWire node {}",
        remote.label(),
        remote.node
    );
    let code = match &opts.dump_frame {
        Some(out) => dump_frame(
            remote.node,
            remote
                .is_virtual()
                .then(|| virtual_size(opts.width, opts.height)),
            out,
        ),
        None => present(opts, remote.clone()),
    };
    remote.stop();
    code
}

/// Latest complete frame from the capture thread, plus whether capture has ended.
#[derive(Default)]
struct Frames {
    latest: Option<Vec<u8>>,
    ended: bool,
    /// Frames read from gst, shown or not.
    read: u64,
}

/// The PipeWire state of Mutter's stream node `node`, our capture node and the links between
/// them, from `pw-dump`, as one line for the log.
fn stream_report(node: u32) -> String {
    match Command::new("pw-dump").stderr(Stdio::null()).output() {
        Ok(o) if o.status.success() => {
            summarize_dump(&String::from_utf8_lossy(&o.stdout), node, &capture_name())
        }
        Ok(o) => format!("pw-dump exited with {}", o.status),
        Err(e) => format!("pw-dump: {e}"),
    }
}

/// See [`stream_report`]: `dump` is `pw-dump`'s JSON.
fn summarize_dump(dump: &str, node: u32, capture: &str) -> String {
    use serde_json::Value;
    let Ok(Value::Array(objs)) = serde_json::from_str::<Value>(dump) else {
        return "pw-dump printed no JSON array".into();
    };
    let id_of = |o: &Value| o.get("id").and_then(Value::as_u64);
    let info = |o: &Value, k: &str| o.pointer(&format!("/info/{k}")).cloned();
    let text = |v: Option<Value>| match v {
        Some(Value::String(s)) => s,
        Some(Value::Null) | None => "-".into(),
        Some(v) => v.to_string(),
    };
    let is = |o: &Value, t: &str| {
        o.get("type").and_then(Value::as_str) == Some(&format!("PipeWire:Interface:{t}"))
    };
    let cap_id = objs
        .iter()
        .find(|o| {
            is(o, "Node")
                && o.pointer("/info/props/node.name").and_then(Value::as_str) == Some(capture)
        })
        .and_then(id_of);
    let format = |o: &Value| match o.pointer("/info/params/Format/0") {
        Some(f) => format!(
            " {} {}x{} @{}",
            text(f.get("format").cloned()),
            text(f.pointer("/size/width").cloned()),
            text(f.pointer("/size/height").cloned()),
            text(f.pointer("/framerate").cloned()),
        ),
        None => " (no format)".into(),
    };
    let mut parts = Vec::new();
    for (label, id) in [
        ("Mutter's node", Some(node as u64)),
        ("capture node", cap_id),
    ] {
        match id.and_then(|id| objs.iter().find(|o| is(o, "Node") && id_of(o) == Some(id))) {
            Some(o) => parts.push(format!(
                "{label} {} {} error {}{}",
                id.unwrap_or_default(),
                text(info(o, "state")),
                text(info(o, "error")),
                format(o)
            )),
            None => parts.push(format!("{label} not found")),
        }
    }
    let links: Vec<String> = objs
        .iter()
        .filter(|o| {
            is(o, "Link")
                && info(o, "output-node-id").and_then(|v| v.as_u64()) == Some(node as u64)
                && (cap_id.is_none() || info(o, "input-node-id").and_then(|v| v.as_u64()) == cap_id)
        })
        .map(|o| {
            format!(
                "{} error {}",
                text(info(o, "state")),
                text(info(o, "error"))
            )
        })
        .collect();
    if links.is_empty() {
        parts.push("no link between them".into());
    } else {
        parts.push(format!("link(s): {}", links.join(", ")));
    }
    parts.join("; ")
}

/// One gst capture of the recorded monitor, at the window size.
struct Capture {
    gst: GstCapture,
    frames: Arc<Mutex<Frames>>,
}

/// The gst elements after pipewiresrc that turn the stream into `w`x`h` BGRx frames on stdout.
/// A monitor's frames are scaled to fit; a virtual monitor gets the size asked for upstream,
/// which is what makes Mutter size it to the window.
fn capture_tail(w: u32, h: u32, virt: bool) -> Vec<String> {
    let mut tail: Vec<String> = vec!["videoconvert".into(), "!".into()];
    if !virt {
        tail.extend(["videoscale", "!"].map(String::from));
    }
    tail.push(format!("video/x-raw,format=BGRx,width={w},height={h}"));
    tail.extend(["!", "fdsink", "fd=1"].map(String::from));
    tail
}

impl Capture {
    fn start(remote: &Remote, w: u32, h: u32, wake: Arc<OwnedFd>) -> Result<Capture> {
        let frame_len = (w * h * 4) as usize;
        let tail = capture_tail(w, h, remote.is_virtual());
        let mut gst = spawn_capture(remote.node, &[], &tail, Stdio::piped())?;
        let mut stdout = gst.child.stdout.take().unwrap();
        let frames = Arc::new(Mutex::new(Frames::default()));
        {
            let frames = frames.clone();
            std::thread::spawn(move || loop {
                let mut buf = vec![0u8; frame_len];
                let ok = stdout.read_exact(&mut buf).is_ok();
                {
                    let mut f = frames.lock().unwrap();
                    if ok {
                        f.latest = Some(buf);
                        f.read += 1;
                    } else {
                        f.ended = true;
                    }
                }
                let _ = rustix::io::write(&*wake, &[1]);
                if !ok {
                    break;
                }
            });
        }
        Ok(Capture { gst, frames })
    }

    fn stop(&mut self) {
        let _ = self.gst.kill();
        let _ = self.gst.wait();
    }
}

/// Wakes the present loop whenever Mutter's monitor configuration changes, so a stream it
/// dropped is noticed at once. Best effort: the periodic check covers a failure here.
fn watch_monitors(changed: Arc<AtomicBool>, wake: Arc<OwnedFd>) {
    std::thread::spawn(move || {
        let Ok(conn) = zbus::blocking::Connection::session() else {
            return;
        };
        let Ok(rule) = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface(DISPLAY_CONFIG)
            .and_then(|b| b.member("MonitorsChanged"))
            .map(|b| b.build())
        else {
            return;
        };
        let Ok(signals) = zbus::blocking::MessageIterator::for_match_rule(rule, &conn, Some(8))
        else {
            return;
        };
        for _ in signals.flatten() {
            changed.store(true, Ordering::SeqCst);
            let _ = rustix::io::write(&*wake, &[1]);
        }
    });
}

fn present(opts: &Opts, remote: Arc<Remote>) -> Result<i32> {
    let (w, h) = if remote.is_virtual() {
        virtual_size(opts.width, opts.height)
    } else {
        (opts.width, opts.height)
    };
    let (wake_r, wake_w) =
        rustix::pipe::pipe().map_err(|e| Error::internal(format!("pipe: {e}")))?;
    let wake_w = Arc::new(wake_w);
    let mut cap = Capture::start(&remote, w, h, wake_w.clone())?;
    // A virtual monitor is scaled once Mutter has made it, which is when its first frame comes.
    let mut scale_pending = opts.scale > 0.0 && remote.is_virtual();
    let changed = Arc::new(AtomicBool::new(false));
    watch_monitors(changed.clone(), wake_w.clone());

    let conn = Connection::connect_to_env()
        .map_err(|e| Error::not_found(format!("host compositor (WAYLAND_DISPLAY): {e}")))?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let (clip_tx, clip_rx): (Sender<clipboard::Event>, Receiver<clipboard::Event>) =
        std::sync::mpsc::channel();
    watch_clipboard(&remote, &clip_tx, &wake_w);
    let mut st = State::new(remote, w, h, clip_tx.clone(), wake_w.clone());
    queue.roundtrip(&mut st).map_err(wl_err)?;
    st.create_window(&qh)?;
    st.create_data_devices(&qh);
    queue.roundtrip(&mut st).map_err(wl_err)?;

    let mut next_check = Instant::now() + CHECK_EVERY;
    // A virtual monitor exists, with its scale, only once frames come: read its input unit then.
    let mut unit_unread = true;
    // Quick re-checks after a monitor change: Mutter may drop the stream a moment later.
    let mut quick_checks = 0u32;
    let mut restarts: Vec<Instant> = Vec::new();
    // Frames taken from the capture, and the counts when the monitors last changed, so the log
    // shows whether a stalled picture is Mutter not sending frames or the compositor not
    // showing them.
    let mut taken: u64 = 0;
    let mut since_change: Option<(Instant, u64, u64)> = None;
    // When the monitors last changed and how many frames gst had given then, until a frame
    // comes or the stall is reported.
    let mut stall_watch: Option<(Instant, u64)> = None;
    // When to start a fresh capture after the monitors changed (see [`RECAPTURE_AFTER_CHANGE`]).
    let mut recapture_at: Option<Instant> = None;
    let code = loop {
        queue.dispatch_pending(&mut st).map_err(wl_err)?;
        while let Ok(ev) = clip_rx.try_recv() {
            st.clipboard_event(&qh, ev);
        }
        if st.closed {
            break 0;
        }
        let read = cap.frames.lock().unwrap().read;
        if changed.swap(false, Ordering::SeqCst) {
            quick_checks = 4;
            next_check = Instant::now() + Duration::from_millis(250);
            since_change = Some((Instant::now(), taken, st.commits));
            // The scale may be what changed (GNOME Settings > Displays, or ours).
            st.read_input_unit();
            stall_watch = Some((Instant::now(), read));
            if st.remote.is_virtual() {
                recapture_at = Some(Instant::now() + RECAPTURE_AFTER_CHANGE);
            }
        }
        let mut recapture_failed = false;
        if recapture_at.is_some_and(|t| Instant::now() >= t) {
            recapture_at = None;
            cap.stop();
            match Capture::start(&st.remote, st.width, st.height, wake_w.clone()) {
                Ok(c) => {
                    eprintln!("bridge: started a fresh capture after the monitor change");
                    cap = c;
                    // The new capture counts its frames from 0.
                    stall_watch = stall_watch.map(|(at, _)| (at, 0));
                }
                Err(e) => {
                    eprintln!("bridge: could not capture again after the monitor change: {e}");
                    recapture_failed = true;
                }
            }
        }
        let read = cap.frames.lock().unwrap().read;
        if let Some((at, t0, c0)) = since_change {
            if at.elapsed() >= REPORT_AFTER_CHANGE {
                since_change = None;
                eprintln!(
                    "bridge: Mutter's monitors changed; in the {}s after, {} frame(s) came from the stream and {} were shown{}",
                    at.elapsed().as_secs(),
                    taken - t0,
                    st.commits - c0,
                    st.waiting_note(),
                );
            }
        }
        if let Some((at, r0)) = stall_watch {
            if read != r0 {
                if at.elapsed() >= REPORT_AFTER_CHANGE {
                    eprintln!(
                        "bridge: the stream's first frame after the monitor change came {:.1}s after it",
                        at.elapsed().as_secs_f32()
                    );
                }
                stall_watch = None;
            } else if at.elapsed() >= STALL_AFTER_CHANGE {
                stall_watch = None;
                eprintln!(
                    "bridge: no frame from the stream {}s after Mutter's monitors changed; {}",
                    at.elapsed().as_secs(),
                    stream_report(st.remote.node)
                );
            }
        }
        if let Some((nw, nh)) = st.resize.take() {
            eprintln!(
                "bridge: window is now {nw}x{nh}; {}",
                if st.remote.is_virtual() {
                    "resizing the virtual monitor"
                } else {
                    "scaling the monitor to fit"
                }
            );
            st.resize_buffers(&qh, nw, nh)?;
            cap.stop();
            cap = Capture::start(&st.remote, nw, nh, wake_w.clone())?;
            // Mutter keeps the scale of a monitor it resizes; this only covers one still at 1.
            scale_pending = opts.scale > 0.0 && st.remote.is_virtual();
            continue;
        }
        let (frame, ended) = {
            let mut f = cap.frames.lock().unwrap();
            (f.latest.take(), f.ended)
        };
        let lost = if recapture_failed {
            Some(1)
        } else if ended {
            let s = cap.gst.wait().ok().and_then(|s| s.code()).unwrap_or(1);
            eprintln!("bridge: capture ended (gst-launch-1.0 exited with {s})");
            Some(if s == 0 { 1 } else { s })
        } else if Instant::now() >= next_check {
            if quick_checks > 0 {
                quick_checks -= 1;
                next_check = Instant::now() + Duration::from_millis(500);
            } else {
                next_check = Instant::now() + CHECK_EVERY;
            }
            (!st.remote.alive()).then(|| {
                eprintln!("bridge: Mutter dropped the stream of {}", st.remote.label());
                1
            })
        } else {
            None
        };
        if let Some(code) = lost {
            restarts.retain(|t| t.elapsed() < Duration::from_secs(60));
            if restarts.len() >= MAX_RESTARTS_PER_MINUTE {
                eprintln!("bridge: the stream ended {MAX_RESTARTS_PER_MINUTE} times within a minute; giving up");
                break code;
            }
            restarts.push(Instant::now());
            cap.stop();
            st.remote.stop();
            let remote = match Remote::open(opts) {
                Ok(r) => Arc::new(r),
                Err(e) => {
                    eprintln!("bridge: could not record {} again: {e}", st.remote.label());
                    break code;
                }
            };
            eprintln!(
                "bridge: recording {} again as PipeWire node {}",
                remote.label(),
                remote.node
            );
            scale_pending = opts.scale > 0.0 && remote.is_virtual();
            cap = match Capture::start(&remote, st.width, st.height, wake_w.clone()) {
                Ok(c) => c,
                Err(e) => {
                    remote.stop();
                    return Err(e);
                }
            };
            watch_clipboard(&remote, &clip_tx, &wake_w);
            st.remote = remote;
            unit_unread = true;
            st.clipboard_session_started();
            st.touches.clear();
            next_check = Instant::now() + CHECK_EVERY;
            continue;
        }
        if frame.is_some() && scale_pending {
            scale_pending = false;
            match only_connector(&st.remote.conn) {
                Some(c) => apply_scale(&st.remote.conn, &c, opts.scale),
                None => eprintln!("bridge: could not find the virtual monitor to scale it"),
            }
            unit_unread = true;
        }
        if frame.is_some() && unit_unread {
            unit_unread = false;
            st.read_input_unit();
        }
        if let Some(frame) = frame {
            taken += 1;
            if !st.present(&qh, &frame) {
                // No free buffer or the last frame isn't shown yet: keep it for the next wakeup.
                cap.frames.lock().unwrap().latest.get_or_insert(frame);
            }
        }
        // A compositor that is busy (Selkie's, while its window is replaced) leaves the socket full:
        // that is a wait, not an error. The rest goes out once the socket takes it.
        let unsent = match conn.flush() {
            Ok(()) => false,
            Err(e) if would_block(&e) => true,
            Err(e) => return Err(Error::internal(format!("wayland: {e}"))),
        };
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let wl_fd = guard.connection_fd();
        let wl_wants = if unsent {
            rustix::event::PollFlags::IN | rustix::event::PollFlags::OUT
        } else {
            rustix::event::PollFlags::IN
        };
        let mut fds = [
            rustix::event::PollFd::new(&wl_fd, wl_wants),
            rustix::event::PollFd::new(&wake_r, rustix::event::PollFlags::IN),
        ];
        let wake_at = recapture_at.map_or(next_check, |t| t.min(next_check));
        let wait = wake_at.saturating_duration_since(Instant::now());
        let timeout = rustix::event::Timespec {
            tv_sec: wait.as_secs() as _,
            tv_nsec: wait.subsec_nanos() as _,
        };
        match rustix::event::poll(&mut fds, Some(&timeout)) {
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(Error::internal(format!("poll: {e}"))),
        }
        let (wl_ready, wake_ready) = (!fds[0].revents().is_empty(), !fds[1].revents().is_empty());
        let wl_readable = fds[0].revents().intersects(!rustix::event::PollFlags::OUT);
        if wl_ready && wl_readable {
            match guard.read() {
                Ok(_) => {}
                // Ready, and then nothing to read: another wait.
                Err(e) if would_block(&e) => {}
                Err(e) => return Err(Error::internal(format!("wayland: {e}"))),
            }
        } else {
            drop(guard);
        }
        if wake_ready {
            let mut b = [0u8; 64];
            let _ = rustix::io::read(&wake_r, &mut b);
        }
    };
    cap.stop();
    // `run` stops the session it started; stop the one we hold if it is a later one.
    st.remote.stop();
    Ok(code)
}

/// Passes `remote`'s clipboard signals to the present loop.
fn watch_clipboard(remote: &Remote, tx: &Sender<clipboard::Event>, wake: &Arc<OwnedFd>) {
    if let Some(signals) = remote.clip_signals.lock().unwrap().take() {
        clipboard::watch(signals, tx.clone(), wake.clone());
    }
}

/// Whether a Wayland call only found the socket full or empty for now.
fn would_block(e: &wayland_client::backend::WaylandError) -> bool {
    matches!(e, wayland_client::backend::WaylandError::Io(io) if io.kind() == std::io::ErrorKind::WouldBlock)
}

fn wl_err(e: impl std::fmt::Display) -> Error {
    Error::internal(format!("wayland: {e}"))
}

struct Buf {
    buffer: wl_buffer::WlBuffer,
    offset: usize,
    busy: bool,
}

/// How much to scale input from window coordinates to stream coordinates. A monitor keeps the
/// size the bridge started at, so input on a window of another size is scaled to it; a virtual
/// monitor is always the window's size, and takes input in units of `unit` of its pixels (see
/// [`pixels_per_input_unit`]).
fn input_scale(start: (u32, u32), now: (u32, u32), virt: bool, unit: f64) -> (f64, f64) {
    if virt {
        return (unit.recip(), unit.recip());
    }
    if now.0 == 0 || now.1 == 0 {
        return (1.0, 1.0);
    }
    (start.0 as f64 / now.0 as f64, start.1 as f64 / now.1 as f64)
}

/// The size a configure asks for, if it is one to resize to: xdg_toplevel sends 0x0 when the
/// client may choose, and the same size again on other changes (focus, states). For a virtual
/// monitor that is the [`virtual_size`] of the window.
fn configured_size(asked: (i32, i32), now: (u32, u32), virt: bool) -> Option<(u32, u32)> {
    let (w, h) = asked;
    if w <= 0 || h <= 0 {
        return None;
    }
    let size = if virt {
        virtual_size(w as u32, h as u32)
    } else {
        (w as u32, h as u32)
    };
    (size != now).then_some(size)
}

struct State {
    remote: Arc<Remote>,
    /// The window's current size, which is also the size of the frames and buffers.
    width: u32,
    height: u32,
    /// The size the bridge started at (`--width`, `--height`).
    start: (u32, u32),
    /// Size from the last xdg_toplevel configure, applied on the xdg_surface configure after it.
    asked: (i32, i32),
    /// A new window size for the present loop to switch to.
    resize: Option<(u32, u32)>,
    /// Counts buffer sets, so a release of a buffer from an older set is ignored.
    generation: u32,
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    seats: Vec<wl_seat::WlSeat>,
    surface: Option<wl_surface::WlSurface>,
    toplevel: Option<xdg_toplevel::XdgToplevel>,
    configured: bool,
    frame_pending: bool,
    /// Frames committed to the host compositor.
    commits: u64,
    bufs: Vec<Buf>,
    mem: Option<(OwnedFd, *mut u8, usize)>,
    pointer: (f64, f64),
    /// A virtual monitor's [`pixels_per_input_unit`], as last read.
    input_unit: f64,
    touches: HashMap<i32, (f64, f64)>,
    closed: bool,
    clip: clipboard::HostClipboard,
    /// For the clipboard threads to reach the present loop.
    clip_tx: Sender<clipboard::Event>,
    wake: Arc<OwnedFd>,
    text: text_input::HostTextInput,
}

impl State {
    fn new(
        remote: Arc<Remote>,
        width: u32,
        height: u32,
        clip_tx: Sender<clipboard::Event>,
        wake: Arc<OwnedFd>,
    ) -> Self {
        State {
            remote,
            width,
            height,
            start: (width, height),
            asked: (0, 0),
            resize: None,
            generation: 0,
            compositor: None,
            shm: None,
            wm_base: None,
            seats: Vec::new(),
            surface: None,
            toplevel: None,
            configured: false,
            frame_pending: false,
            commits: 0,
            bufs: Vec::new(),
            mem: None,
            pointer: (0.0, 0.0),
            input_unit: 1.0,
            touches: HashMap::new(),
            closed: false,
            clip: clipboard::HostClipboard::default(),
            clip_tx,
            wake,
            text: text_input::HostTextInput::default(),
        }
    }

    fn create_window(&mut self, qh: &QueueHandle<State>) -> Result<()> {
        let missing = |what: &str| Error::not_found(format!("host compositor has no {what}"));
        let compositor = self
            .compositor
            .clone()
            .ok_or_else(|| missing("wl_compositor"))?;
        let wm_base = self.wm_base.clone().ok_or_else(|| missing("xdg_wm_base"))?;
        self.alloc_buffers(qh)?;
        let surface = compositor.create_surface(qh, ());
        let xs = wm_base.get_xdg_surface(&surface, qh, ());
        let top = xs.get_toplevel(qh, ());
        top.set_title("droidc session".into());
        top.set_app_id("droidc-bridge".into());
        top.set_fullscreen(None);
        surface.commit();
        self.surface = Some(surface);
        self.toplevel = Some(top);
        Ok(())
    }

    /// Switches to `w`x`h` buffers. The old ones are destroyed; what the host compositor shows
    /// stays until the next frame is committed.
    fn resize_buffers(&mut self, qh: &QueueHandle<State>, w: u32, h: u32) -> Result<()> {
        for b in self.bufs.drain(..) {
            b.buffer.destroy();
        }
        if let Some((_, ptr, len)) = self.mem.take() {
            // SAFETY: our own mapping from `alloc_buffers`; no buffer points into it any more.
            let _ = unsafe { rustix::mm::munmap(ptr.cast(), len) };
        }
        self.width = w;
        self.height = h;
        self.frame_pending = false;
        self.alloc_buffers(qh)
    }

    /// Two XRGB8888 buffers of the window's size in one shared-memory pool.
    fn alloc_buffers(&mut self, qh: &QueueHandle<State>) -> Result<()> {
        let shm = self
            .shm
            .clone()
            .ok_or_else(|| Error::not_found("host compositor has no wl_shm"))?;
        self.generation += 1;
        let stride = self.width as usize * 4;
        let size = stride * self.height as usize;
        let fd = rustix::fs::memfd_create("droidc-bridge", rustix::fs::MemfdFlags::CLOEXEC)
            .map_err(|e| Error::internal(format!("memfd_create: {e}")))?;
        rustix::fs::ftruncate(&fd, (size * 2) as u64)
            .map_err(|e| Error::internal(format!("ftruncate: {e}")))?;
        // SAFETY: a fresh shared mapping of our own memfd, unmapped only by `resize_buffers`.
        let ptr = unsafe {
            rustix::mm::mmap(
                std::ptr::null_mut(),
                size * 2,
                rustix::mm::ProtFlags::READ | rustix::mm::ProtFlags::WRITE,
                rustix::mm::MapFlags::SHARED,
                &fd,
                0,
            )
        }
        .map_err(|e| Error::internal(format!("mmap: {e}")))? as *mut u8;
        let pool = shm.create_pool(fd.as_fd(), (size * 2) as i32, qh, ());
        for i in 0..2 {
            let buffer = pool.create_buffer(
                (i * size) as i32,
                self.width as i32,
                self.height as i32,
                stride as i32,
                wl_shm::Format::Xrgb8888,
                qh,
                (self.generation, i),
            );
            self.bufs.push(Buf {
                buffer,
                offset: i * size,
                busy: false,
            });
        }
        pool.destroy();
        self.mem = Some((fd, ptr, size * 2));
        Ok(())
    }

    /// Copies `frame` into a free buffer and commits it; false if it has to wait.
    fn present(&mut self, qh: &QueueHandle<State>, frame: &[u8]) -> bool {
        if !self.configured || self.frame_pending {
            return false;
        }
        if frame.len() != self.width as usize * self.height as usize * 4 {
            // From a capture at the size before a resize: drop it.
            return true;
        }
        let Some(i) = self.bufs.iter().position(|b| !b.busy) else {
            return false;
        };
        let (_, base, _) = self.mem.as_ref().unwrap();
        // SAFETY: the buffer region is inside our mapping and not in use by the compositor (!busy).
        unsafe {
            std::ptr::copy_nonoverlapping(
                frame.as_ptr(),
                base.add(self.bufs[i].offset),
                frame.len(),
            );
        }
        let s = self.surface.as_ref().unwrap();
        s.attach(Some(&self.bufs[i].buffer), 0, 0);
        s.damage_buffer(0, 0, self.width as i32, self.height as i32);
        s.frame(qh, ());
        s.commit();
        self.bufs[i].busy = true;
        self.frame_pending = true;
        self.commits += 1;
        true
    }

    /// What the window is waiting on from the host compositor, for the log.
    fn waiting_note(&self) -> String {
        let busy = self.bufs.iter().filter(|b| b.busy).count();
        match (self.configured, self.frame_pending, busy) {
            (false, ..) => " (the window is not configured yet)".into(),
            (true, true, _) => format!(
                " (waiting for the compositor's frame callback; {busy} of {} buffers held)",
                self.bufs.len()
            ),
            (true, false, b) if b == self.bufs.len() => {
                " (the compositor holds every buffer)".into()
            }
            _ => String::new(),
        }
    }

    fn stream(&self) -> &str {
        self.remote.stream.as_str()
    }

    /// Reads a virtual monitor's input unit again, keeping the last one if Mutter can't say.
    fn read_input_unit(&mut self) {
        if !self.remote.is_virtual() {
            return;
        }
        if let Some(unit) = current_input_unit(&self.remote.conn) {
            if unit != self.input_unit {
                eprintln!("bridge: input is in units of {unit} pixels of the virtual monitor");
                self.input_unit = unit;
            }
        }
    }

    /// Window coordinates to stream coordinates.
    fn to_stream(&self, x: f64, y: f64) -> (f64, f64) {
        let (sx, sy) = input_scale(
            self.start,
            (self.width, self.height),
            self.remote.is_virtual(),
            self.input_unit,
        );
        (x * sx, y * sy)
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        st: &mut Self,
        reg: &wl_registry::WlRegistry,
        ev: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = ev
        {
            match interface.as_str() {
                "wl_compositor" => st.compositor = Some(reg.bind(name, version.min(4), qh, ())),
                "wl_shm" => st.shm = Some(reg.bind(name, 1, qh, ())),
                "xdg_wm_base" => st.wm_base = Some(reg.bind(name, version.min(2), qh, ())),
                "wl_seat" => {
                    let seat = reg.bind(name, version.min(5), qh, ());
                    st.text.add_seat(&seat, qh);
                    st.seats.push(seat);
                }
                "zwp_text_input_manager_v3" => {
                    st.text.manager = Some(reg.bind(name, 1, qh, ()));
                    for seat in st.seats.clone() {
                        st.text.add_seat(&seat, qh);
                    }
                }
                "wl_data_device_manager" => {
                    st.clip.manager = Some(reg.bind(name, version.min(3), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for State {
    fn event(
        _: &mut Self,
        b: &xdg_wm_base::XdgWmBase,
        ev: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = ev {
            b.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for State {
    fn event(
        st: &mut Self,
        s: &xdg_surface::XdgSurface,
        ev: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = ev {
            s.ack_configure(serial);
            st.configured = true;
            let virt = st.remote.is_virtual();
            if let Some(size) = configured_size(st.asked, (st.width, st.height), virt) {
                st.resize = Some(size);
            }
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for State {
    fn event(
        st: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        ev: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match ev {
            xdg_toplevel::Event::Close => st.closed = true,
            xdg_toplevel::Event::Configure { width, height, .. } => st.asked = (width, height),
            _ => {}
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, (u32, usize)> for State {
    fn event(
        st: &mut Self,
        _: &wl_buffer::WlBuffer,
        ev: wl_buffer::Event,
        (generation, i): &(u32, usize),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = ev {
            if *generation == st.generation {
                st.bufs[*i].busy = false;
            }
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        st: &mut Self,
        _: &wl_callback::WlCallback,
        ev: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = ev {
            st.frame_pending = false;
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        _: &mut Self,
        seat: &wl_seat::WlSeat,
        ev: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(c),
        } = ev
        {
            if c.contains(wl_seat::Capability::Pointer) {
                seat.get_pointer(qh, ());
            }
            if c.contains(wl_seat::Capability::Keyboard) {
                seat.get_keyboard(qh, ());
            }
            if c.contains(wl_seat::Capability::Touch) {
                seat.get_touch(qh, ());
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for State {
    fn event(
        st: &mut Self,
        _: &wl_pointer::WlPointer,
        ev: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let r = st.remote.clone();
        match ev {
            wl_pointer::Event::Enter {
                surface_x,
                surface_y,
                ..
            }
            | wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                st.pointer = (surface_x, surface_y);
                let (x, y) = st.to_stream(surface_x, surface_y);
                r.notify("NotifyPointerMotionAbsolute", &(st.stream(), x, y));
            }
            wl_pointer::Event::Button { button, state, .. } => {
                let pressed = matches!(state, WEnum::Value(wl_pointer::ButtonState::Pressed));
                r.notify("NotifyPointerButton", &(button as i32, pressed));
            }
            wl_pointer::Event::Axis { axis, value, .. } => {
                let (dx, dy) = match axis {
                    WEnum::Value(wl_pointer::Axis::HorizontalScroll) => (value, 0.0),
                    _ => (0.0, value),
                };
                r.notify("NotifyPointerAxis", &(dx, dy, 0u32));
            }
            wl_pointer::Event::AxisStop { .. } => {
                // 1 = finish: ends a kinetic scroll sequence.
                r.notify("NotifyPointerAxis", &(0.0f64, 0.0f64, 1u32));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for State {
    fn event(
        st: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        ev: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Enter { serial, .. } = ev {
            st.clip.serial = serial;
        }
        // wl_keyboard key codes are evdev codes, which is what NotifyKeyboardKeycode takes.
        if let wl_keyboard::Event::Key { key, state, .. } = ev {
            let pressed = matches!(state, WEnum::Value(wl_keyboard::KeyState::Pressed));
            st.remote.notify("NotifyKeyboardKeycode", &(key, pressed));
        }
    }
}

impl Dispatch<wl_touch::WlTouch, ()> for State {
    fn event(
        st: &mut Self,
        _: &wl_touch::WlTouch,
        ev: wl_touch::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let r = st.remote.clone();
        match ev {
            wl_touch::Event::Down { id, x, y, .. } => {
                st.touches.insert(id, (x, y));
                let (x, y) = st.to_stream(x, y);
                r.notify("NotifyTouchDown", &(st.stream(), id as u32, x, y));
            }
            wl_touch::Event::Motion { id, x, y, .. } => {
                st.touches.insert(id, (x, y));
                let (x, y) = st.to_stream(x, y);
                r.notify("NotifyTouchMotion", &(st.stream(), id as u32, x, y));
            }
            wl_touch::Event::Up { id, .. } => {
                st.touches.remove(&id);
                r.notify("NotifyTouchUp", &(id as u32,));
            }
            wl_touch::Event::Cancel => {
                for id in std::mem::take(&mut st.touches).into_keys() {
                    r.notify("NotifyTouchUp", &(id as u32,));
                }
            }
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(State: ignore wl_compositor::WlCompositor);
wayland_client::delegate_noop!(State: ignore wl_shm::WlShm);
wayland_client::delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(State: ignore wl_surface::WlSurface);

#[cfg(test)]
mod tests {
    #[test]
    fn a_stall_report_names_the_nodes_states_formats_and_link() {
        let dump = r#"[
          {"id": 56, "type": "PipeWire:Interface:Node", "info": {"state": "paused", "error": null,
            "props": {"node.name": "gnome-shell"},
            "params": {"Format": [{"format": "BGRx", "size": {"width": 1080, "height": 1920},
              "framerate": {"num": 0, "denom": 1}}]}}},
          {"id": 70, "type": "PipeWire:Interface:Node", "info": {"state": "running", "error": null,
            "props": {"node.name": "droidc-bridge-1"}, "params": {}}},
          {"id": 80, "type": "PipeWire:Interface:Link", "info": {"output-node-id": 56,
            "input-node-id": 70, "state": "active", "error": null}},
          {"id": 81, "type": "PipeWire:Interface:Link", "info": {"output-node-id": 9,
            "input-node-id": 70, "state": "error", "error": "x"}}
        ]"#;
        assert_eq!(
            super::summarize_dump(dump, 56, "droidc-bridge-1"),
            "Mutter's node 56 paused error - BGRx 1080x1920 @{\"num\":0,\"denom\":1}; \
             capture node 70 running error - (no format); link(s): active error -"
        );
        assert_eq!(
            super::summarize_dump("[]", 56, "droidc-bridge-1"),
            "Mutter's node not found; capture node not found; no link between them"
        );
        assert_eq!(
            super::summarize_dump("not json", 56, "x"),
            "pw-dump printed no JSON array"
        );
    }

    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn executable(dir: &std::path::Path, name: &str, body: &str) -> String {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_str().unwrap().to_string()
    }

    #[test]
    fn capture_preflight_names_missing_tools_and_plugin() {
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing").display().to_string();
        let gst = executable(
            dir.path(),
            "gst",
            "echo 'WARNING: erroneous pipeline: no property \"droidc-probe-invalid\" in element \"pipewiresrc\"' >&2; exit 1",
        );
        let link = executable(dir.path(), "link", "exit 0");
        assert!(check_capture_tools_with(&gst, &link).is_ok());
        let err = check_capture_tools_with(&missing, &link).unwrap_err();
        assert_eq!(err.kind, crate::error::ErrorKind::NotFound);
        assert!(err.message.contains("gst-launch-1.0"));
        assert!(check_capture_tools_with(&gst, &missing).is_ok());
        let no_plugin = executable(
            dir.path(),
            "no-plugin",
            "echo 'ERROR: pipeline could not be constructed: no element \"pipewiresrc\".' >&2; exit 1",
        );
        let err = check_capture_tools_with(&no_plugin, &link).unwrap_err();
        assert_eq!(err.kind, crate::error::ErrorKind::NotFound);
        assert!(err.message.contains("pipewiresrc"));
        let broken = executable(dir.path(), "broken", "echo 'registry failed' >&2; exit 1");
        let err = check_capture_tools_with(&broken, &link).unwrap_err();
        assert_eq!(err.kind, crate::error::ErrorKind::Internal);
        assert!(err.message.contains("registry failed"));
        let bad_link = executable(dir.path(), "bad-link", "echo 'link failed' >&2; exit 1");
        let err = check_capture_tools_with(&gst, &bad_link).unwrap_err();
        assert_eq!(err.kind, crate::error::ErrorKind::Internal);
        assert!(err.message.contains("link failed"));
        std::fs::set_permissions(&link, std::fs::Permissions::from_mode(0o600)).unwrap();
        let err = check_capture_tools_with(&gst, &link).unwrap_err();
        assert!(err.message.contains("pw-link"));
        let misleading = executable(
            dir.path(),
            "misleading",
            "echo 'no property \"droidc-probe-invalid\"' >&2; exit 0",
        );
        assert!(check_capture_tools_with(&misleading, &link).is_err());
    }

    #[test]
    fn capture_reports_pipeline_stderr() {
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let gst = executable(
            dir.path(),
            "gst",
            "echo 'pipeline failed to negotiate' >&2; exit 1",
        );
        let link = executable(dir.path(), "link", "sleep 0.1; exit 1");
        let err = spawn_capture_with(42, &[], &[], Stdio::null(), &gst, &link).unwrap_err();
        assert!(err.message.contains("before it was linked"));
        assert!(err.message.contains("pipeline failed to negotiate"));
    }

    #[test]
    fn linked_capture_drains_stderr_before_wait_returns() {
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let gst = executable(
            dir.path(),
            "gst",
            "sleep 0.1; echo 'late pipeline failure' >&2; exit 1",
        );
        let link = executable(
            dir.path(),
            "link",
            &format!(
                "printf '%s\\n' \"$@\" > '{}'; exit 0",
                dir.path().join("link-args").display()
            ),
        );
        let mut capture = spawn_capture_with(42, &[], &[], Stdio::null(), &gst, &link).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("link-args")).unwrap(),
            format!("42\n{}\n", capture_name())
        );
        assert!(capture.link.is_none());
        assert!(capture.diagnostics.is_some());
        assert!(!capture.wait().unwrap().success());
        assert!(capture.diagnostics.is_none());
    }

    #[test]
    fn an_unexecutable_link_tool_does_not_trigger_the_native_fallback() {
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let gst = executable(dir.path(), "gst", "exec sleep 10");
        let link = executable(dir.path(), "link", "exit 0");
        std::fs::set_permissions(&link, std::fs::Permissions::from_mode(0o600)).unwrap();
        let err = spawn_capture_with(42, &[], &[], Stdio::null(), &gst, &link).unwrap_err();
        assert_eq!(err.kind, crate::error::ErrorKind::NotFound);
        assert!(err.message.contains("pw-link"));
        assert!(err.message.contains("Permission denied"));
    }

    #[test]
    fn keyboard_priming_presses_and_releases_shift() {
        let events = keyboard_priming();
        // Shift on its own types nothing, and a release leaves no key held.
        assert_eq!(events, [(PRIME_KEY, true), (PRIME_KEY, false)]);
        assert_eq!(PRIME_KEY, 42, "evdev KEY_LEFTSHIFT");
    }

    #[test]
    fn a_full_socket_is_a_wait_not_an_error() {
        use wayland_client::backend::WaylandError;
        let full = WaylandError::Io(std::io::Error::from(std::io::ErrorKind::WouldBlock));
        assert!(would_block(&full));
        let gone = WaylandError::Io(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
        assert!(!would_block(&gone));
    }

    #[test]
    fn closest_supported_scale() {
        let tablet = [
            1.0,
            1.25,
            1.502347469329834,
            1.748633861541748,
            2.0,
            2.253521203994751,
        ];
        assert_eq!(closest_scale(&tablet, 2.0), Some(2.0));
        assert_eq!(closest_scale(&tablet, 1.5), Some(1.502347469329834));
        assert_eq!(closest_scale(&tablet, 2.125), Some(2.0));
        assert_eq!(closest_scale(&[1.0, 2.0, 3.0], 2.625), Some(3.0));
        assert_eq!(closest_scale(&[1.0, 2.0], 1.4), Some(1.0));
        assert_eq!(closest_scale(&[], 2.0), None);
    }

    #[test]
    fn target_follows_the_compositor() {
        let none: Vec<String> = Vec::new();
        let one = vec!["Meta-0".to_string()];
        assert_eq!(pick_target(None, &none), Target::Virtual);
        assert_eq!(pick_target(None, &one), Target::Monitor("Meta-0".into()));
        assert_eq!(
            pick_target(Some("HDMI-1"), &none),
            Target::Monitor("HDMI-1".into())
        );
        assert_eq!(
            pick_target(Some("Meta-1"), &one),
            Target::Monitor("Meta-1".into())
        );
    }

    #[test]
    fn virtual_capture_asks_for_the_window_size() {
        let virt = capture_tail(1600, 2560, true);
        assert!(!virt.iter().any(|e| e == "videoscale"));
        assert!(virt.contains(&"video/x-raw,format=BGRx,width=1600,height=2560".to_string()));
        let mon = capture_tail(2560, 1600, false);
        assert!(mon.iter().any(|e| e == "videoscale"));
        assert_eq!(mon.last().map(String::as_str), Some("fd=1"));
    }

    #[test]
    fn capture_command_preserves_source_and_pipeline_arguments() {
        let name = format!("droidc-bridge-{}", std::process::id());
        assert_eq!(capture_name(), name);
        let tail = vec!["videoconvert".to_string(), "fd=1".to_string()];
        assert_eq!(
            gst_argv(&["do-timestamp=true", "path=42"], &tail),
            vec![
                "gst-launch-1.0".to_string(),
                "-q".to_string(),
                "pipewiresrc".to_string(),
                "autoconnect=false".to_string(),
                "always-copy=true".to_string(),
                format!("stream-properties=props,node.name={name}"),
                "do-timestamp=true".to_string(),
                "path=42".to_string(),
                "!".to_string(),
                "videoconvert".to_string(),
                "fd=1".to_string(),
            ]
        );
    }

    #[test]
    fn resize_only_on_a_new_size() {
        assert_eq!(configured_size((0, 0), (2560, 1600), false), None);
        assert_eq!(configured_size((2560, 1600), (2560, 1600), false), None);
        assert_eq!(
            configured_size((1600, 2560), (2560, 1600), false),
            Some((1600, 2560))
        );
        assert_eq!(configured_size((-1, 2560), (2560, 1600), false), None);
    }

    #[test]
    fn virtual_monitors_are_sized_for_fractional_scales() {
        // A tablet's 1920x1600 window: 1600 / 1.5 is not whole, 1596 / 1.5 is.
        assert_eq!(virtual_size(1920, 1600), (1920, 1596));
        assert_eq!(virtual_size(1080, 1857), (1080, 1848));
        assert_eq!(virtual_size(1080, 1920), (1080, 1920));
        assert_eq!(virtual_size(8, 1), (8, 1));
        for (w, h) in [
            (1920, 1600),
            (1080, 1857),
            (2560, 1600),
            (1200, 1920),
            (1366, 768),
        ] {
            let (vw, vh) = virtual_size(w, h);
            assert!(w - vw < SIZE_STEP && h - vh < SIZE_STEP);
            for scale in [4.0 / 3.0, 1.5, 2.0, 3.0, 4.0] {
                for side in [vw, vh] {
                    let logical = side as f64 / scale;
                    assert!(
                        (logical - logical.round()).abs() < 1e-9,
                        "{side} at {scale}"
                    );
                }
            }
        }
        // The window's size is compared after rounding, so the same configure again (focus,
        // states) is no resize.
        assert_eq!(configured_size((1920, 1600), (1920, 1596), true), None);
        assert_eq!(
            configured_size((1600, 1920), (1920, 1596), true),
            Some((1596, 1920))
        );
    }

    #[test]
    fn input_follows_the_monitor() {
        assert_eq!(
            input_scale((2560, 1600), (1600, 2560), true, 1.0),
            (1.0, 1.0)
        );
        // A scaled virtual monitor: the window's far corner is the logical monitor's.
        assert_eq!(
            input_scale((2556, 1344), (2556, 1344), true, 2.0),
            (0.5, 0.5)
        );
        // Mutter converts a monitor stream's input itself, whatever the scale.
        assert_eq!(
            input_scale((2560, 1600), (2560, 1600), false, 2.0),
            (1.0, 1.0)
        );
        assert_eq!(
            input_scale((2560, 1600), (1280, 800), false, 1.0),
            (2.0, 2.0)
        );
    }

    #[test]
    fn virtual_input_units_follow_the_layout_mode() {
        assert_eq!(pixels_per_input_unit(Some(1), &[2.0]), Some(2.0));
        // Mutter's documented meaning of an absent layout mode is logical.
        assert_eq!(pixels_per_input_unit(None, &[1.5]), Some(1.5));
        assert_eq!(pixels_per_input_unit(Some(2), &[2.0]), Some(1.0));
        assert_eq!(pixels_per_input_unit(Some(1), &[]), None);
        assert_eq!(pixels_per_input_unit(Some(1), &[1.0, 2.0]), None);
        assert_eq!(pixels_per_input_unit(Some(1), &[0.0]), None);
    }

    #[test]
    fn finds_a_link_into_the_capture() {
        let listing = "mutter:output_1\n  |-> python3.12:input_1\ngnome-shell:output_1\n  |-> droidc-bridge-7:input_1\ndroidc-bridge-7:input_1\n  |<- gnome-shell:output_1\npython3.12:input_1\n  |<- mutter:output_1\n";
        assert!(has_input_link(listing, "droidc-bridge-7"));
        assert!(!has_input_link(listing, "droidc-bridge-8"));
        assert!(!has_input_link(
            "droidc-bridge-7:input_1\n",
            "droidc-bridge-7"
        ));
        // droidc-bridge-70 is another bridge, not this one.
        assert!(!has_input_link(
            "droidc-bridge-70:input_1\n  |<- x:output_1\n",
            "droidc-bridge-7"
        ));
    }

    #[test]
    fn saved_layout() {
        let xml = r#"<monitors version="2">
  <configuration>
    <layoutmode>logical</layoutmode>
    <logicalmonitor>
      <x>0</x><y>0</y><scale>1.5023474693298340</scale><primary>yes</primary>
      <monitor>
        <monitorspec>
          <connector>Meta-0</connector><vendor>MetaVendor</vendor>
          <product>MetaVirtualMonitor</product><serial>0x00</serial>
        </monitorspec>
        <mode><width>2560</width><height>1600</height><rate>60.000</rate></mode>
      </monitor>
    </logicalmonitor>
  </configuration>
</monitors>"#;
        assert!(has_saved_layout(xml, "Meta-0", 2560, 1600));
        assert!(!has_saved_layout(xml, "Meta-0", 1600, 2560));
        assert!(!has_saved_layout(xml, "Meta-1", 2560, 1600));
        assert!(!has_saved_layout(
            "<monitors version=\"2\"/>",
            "Meta-0",
            2560,
            1600
        ));
    }
}
