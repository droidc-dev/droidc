//! `droidc host-link`: one channel between the guest's desktop and Android, for the integration points
//! in `docs/android-integration.md` that are neither sound (`audio-out`) nor media (`media`).
//!
//! Runs inside the guest under `droidc supervise` (so it joins the container's session bus), started by
//! the host (Selkie) with the desktop. Both directions are JSON lines, one object per line, each with a
//! `kind`:
//!
//! - **stdin, host to guest:** Android state the guest should follow. `appearance` sets GNOME's color
//!   scheme, accent color, text size, animations, contrast and 12- or 24-hour clock from Android's.
//! - **stdout, guest to host:** `ready` once the link is up, then requests the host acts on:
//!   `open-uri` for a link the desktop opened (served on the session bus as `dev.droidc.HostLink1`,
//!   see [`crate::open`]), and `keep-awake` while a desktop app holds an idle inhibitor
//!   (see [`crate::awake`]). From the host, `screen-lock` leaves locking and blanking to Android,
//!   `lock-state` marks the session locked and idle in login1 while Android is (see
//!   [`crate::login1::set_hints`]), `do-not-disturb` turns the desktop's notification banners off and
//!   on with Android's (the desktop's own switch goes the other way, see [`crate::dnd`]), `battery` feeds the UPower stand-in on the system bus (see
//!   [`crate::upower`]), `power-save` the power-profiles-daemon stand-in (see
//!   [`crate::power_profiles`]), `network` the `NetworkManager` connectivity stand-in beside them
//!   (see [`crate::network`]), and `sensors` the iio-sensor-proxy stand-in (see [`crate::sensors`]),
//!   which says which sensors the guest reads in `sensors-wanted` lines.
//! - **storage:** from the host, `storage` lists the Android volumes it bound into the guest and which
//!   of their folders are the XDG user dirs; see [`crate::storage`].
//! - **notifications:** `notify` shows (or updates) a guest notification on the host and
//!   `close-notification` withdraws one; from the host, `notification-action` runs a mirrored
//!   notification's button (or its default action, with no `action`), passing typed `text` to a reply,
//!   and `notification-closed` (with an optional `reason`) takes down one the user dismissed on Android.
//!   `ready` lists `capabilities`. See [`crate::notifications`].
//!
//! Commands in the guest reach the host through the link too: it listens on a Unix socket in the
//! container's `/run` ([`SOCKET`], or `DROIDC_HOST_LINK_SOCKET`), and passes a client's one request line on
//! with an `id`. The host answers with `progress` lines (shown to the user while it waits on them) and one
//! `reply`, each carrying that `id`, which go back to that client. Only the kinds in [`CLIENT_KINDS`] are
//! passed on. `droidc adb` is the first client ([`crate::adb`]), `droidc usb` another ([`crate::usb`]). `open-uri` from `droidc open` is answered
//! by the link itself, once the line is written for the host, so links from terminals reach Android
//! without the session bus ([`crate::open`]).
//!
//! Every session of a container (terminals, the desktop) shares that socket, and the host may run more
//! than one link for a while (one starting as an older one stops). A link only ever removes the socket it
//! made, and while it runs it binds the socket again if it goes (see [`keep`]), so a terminal always has a
//! link to reach while any link runs.
//!
//! A line that doesn't parse, or a kind this droidc doesn't know, is reported on stderr and skipped, so
//! a newer host can talk to an older droidc. Status and errors go to stderr. Closing stdin ends the link.
//!
//! Settings are written with the image's `gsettings` (a static droidc can't load GIO), or the program
//! named by `DROIDC_GSETTINGS` (tests). Only values that changed since the last line are written, and a
//! key the image's GNOME doesn't have (`accent-color` before GNOME 47) is tried once, then left alone.

use crate::error::{Error, Result};
use crate::portal_host::{files_dir, LinkHost, ANSWERS_ENV};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use xdg_desktop_portal_droidc::{self as portals, registration, Answer};

use crate::notifications::Mirror;

/// Where the link listens for commands in the guest: `/run` is the container's own, so only this app's
/// processes can reach it.
pub const SOCKET: &str = "/run/droidc-host-link.sock";
/// Overrides [`SOCKET`] (tests).
pub const SOCKET_ENV: &str = "DROIDC_HOST_LINK_SOCKET";
/// Requests a guest command may send the host. Anything else is refused at the socket.
pub const CLIENT_KINDS: [&str; 4] = ["adb-pair", "adb-port", "usb-list", "usb-ask"];
/// A link from a guest command for Android (`droidc open`): written for the host as an `open-uri` line
/// and answered by the link itself.
pub const OPEN_URI: &str = "open-uri";
/// How often a running link checks that its socket is still there.
pub const KEEP_EVERY: std::time::Duration = std::time::Duration::from_secs(2);
/// The longest request line a client may send.
const MAX_REQUEST: u64 = 4096;

/// The socket path this guest uses.
pub fn socket_path() -> String {
    std::env::var(SOCKET_ENV).unwrap_or_else(|_| SOCKET.into())
}

const INTERFACE: &str = "org.gnome.desktop.interface";
const A11Y: &str = "org.gnome.desktop.a11y.interface";

/// Android's look, as the host reads it. Every field is optional: the host sends what it knows.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Appearance {
    /// Night mode is on.
    pub dark: Option<bool>,
    /// The system accent (Material You's `system_accent1_500`), as `#rrggbb`.
    pub accent: Option<String>,
    /// Android's font scale (`Configuration.fontScale`): 1.0 is the default size.
    pub text_scale: Option<f64>,
    /// False when the animator duration scale is 0 ("Remove animations").
    pub animations: Option<bool>,
    /// The contrast level is high (`UiModeManager.getContrast()` at or above 0.5).
    pub high_contrast: Option<bool>,
    /// Android shows a 24-hour clock (`DateFormat.is24HourFormat`).
    pub clock_24h: Option<bool>,
}

/// One line from the host.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum HostMsg {
    Appearance(Appearance),
    /// Android locks and blanks the device: turn GNOME's own lock screen and idle blank off
    /// (see [`crate::awake`]). `by_android: false` leaves GNOME's settings as they are.
    ScreenLock {
        by_android: bool,
    },
    /// Android's keyguard and screen: the session's `LockedHint` and `IdleHint` in login1
    /// (see [`crate::login1::set_hints`]).
    LockState {
        locked: bool,
        #[serde(default = "screen_on")]
        screen_on: bool,
    },
    /// Android's Do Not Disturb is on (any interruption filter but "all"), or off: GNOME's and Phosh's
    /// notification banners follow it (see [`do_not_disturb_settings`]).
    DoNotDisturb {
        on: bool,
    },
    /// Android's battery, served to GNOME as UPower (see [`crate::upower`]).
    Battery(crate::upower::Battery),
    /// Android's battery saver, served to GNOME as power-profiles-daemon's `power-saver` profile
    /// (see [`crate::power_profiles`]).
    PowerSave {
        on: bool,
    },
    /// The device is running short of memory (see [`crate::memory`]).
    Memory {
        level: crate::memory::Level,
    },
    /// Android's default network, served to GLib's network monitor as NetworkManager
    /// (see [`crate::network`]).
    Network(crate::network::Network),
    /// The person's answer to a `verify-user` request (see [`crate::fprint`]).
    UserVerified {
        id: String,
        ok: bool,
    },
    /// What the host keeps of the saved passwords, without the secrets (see [`crate::secrets`]).
    /// Nothing kept yet is no `index`.
    SecretsIndex {
        #[serde(default)]
        index: Option<String>,
    },
    /// The answer to `secrets-unlock`: with `ok` the person confirmed, and `data` is what was kept.
    SecretsUnlocked {
        id: String,
        ok: bool,
        #[serde(default)]
        data: Option<String>,
    },
    /// Android's orientation, light and proximity readings, for the iio-sensor-proxy stand-in.
    Sensors(crate::sensors::Reading),
    /// A tap on a mirrored notification: a button by its id, or the notification itself.
    NotificationAction {
        key: String,
        #[serde(default)]
        action: Option<String>,
        /// What the user typed, for a reply button.
        #[serde(default)]
        text: Option<String>,
    },
    /// The user dismissed a mirrored notification on Android.
    NotificationClosed {
        key: String,
        /// Why: `dismissed` (the user swiped it), `expired` (Android's timeout) or `app` (the host
        /// took it down because we sent `close-notification`). Absent means `dismissed`; a host that
        /// doesn't know the field leaves it out, and one that adds reasons is still understood.
        #[serde(default)]
        reason: Option<String>,
    },
    /// What the user picked in Android's document picker (see [`portals::file_chooser`]).
    FileChooserResult(portals::file_chooser::Answer),
    /// What the person said to an app's question (see [`portals::access`]).
    AccessResult(portals::access::Answer),
    /// Which app the person picked to open something (see [`portals::app_chooser`]).
    ChooseAppResult(portals::app_chooser::Answer),
    /// Android's storage volumes as the host bound them, and which of their folders are the guest's
    /// XDG user dirs (see [`crate::storage`]). Empty when the guest has no access.
    Storage(crate::storage::Storage),
    /// Obtain the current desktop's AT-SPI address on demand.
    AccessibilityBus,
    /// Whether an Android screen reader (TalkBack) is on. The guest's AT-SPI status flags follow it
    /// (see [`crate::accessibility`]); they are off until the host says `enabled: true`.
    ScreenReader {
        enabled: bool,
    },
}

/// What a `host-link` thread asks the AT-SPI worker for.
#[derive(Debug, Clone, Copy, PartialEq)]
enum AccessibilityRequest {
    /// Reply with the live desktop's AT-SPI bus address.
    Address,
    /// Android's screen reader is on or off: remember it and write it to the status flags.
    ScreenReader(bool),
}

/// One line to the host.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum GuestMsg {
    /// The link is up: the host can send state.
    Ready {
        version: &'static str,
        protocol: u32,
        /// What this guest droidc can send beyond the base protocol (see [`crate::notifications::CAPABILITIES`]),
        /// so the host knows which optional fields to expect. Hosts that don't know it skip it.
        capabilities: &'static [&'static str],
    },
    /// Open this link on Android (see [`crate::open`]).
    OpenUri { uri: String },
    /// Keep the screen on (a desktop app holds an idle inhibitor), or let it sleep again.
    KeepAwake { on: bool },
    /// A Linux app asked to share the screen (see [`portals::screencast`]): ask the person and run
    /// `droidc camera-in --screen`, or stop sharing.
    ScreenShare { on: bool },
    /// Something in the guest asks for a fingerprint: have the person confirm on Android and
    /// answer with `user-verified` (see [`crate::fprint`]).
    VerifyUser { id: String },
    /// The Secret Service stand-in is up: send `secrets-index` (see [`crate::secrets`]).
    SecretsOpen,
    /// A Linux app asks for the saved passwords: have the person confirm on Android and answer
    /// with `secrets-unlocked`.
    SecretsUnlock { id: String },
    /// The saved passwords changed: keep these in place of the last ones, `index` to hand back
    /// freely and `data` only after the person confirms.
    SecretsSave { index: String, data: String },
    /// Show a guest notification, or update the one with the same key.
    Notify(Box<crate::notifications::Notification>),
    /// Take a guest notification down.
    CloseNotification { key: String },
    /// Show Android's document picker for an Open or Save dialog (see [`portals::file_chooser`]).
    FileChooser(portals::file_chooser::Request),
    /// Ask the person whether an app may have something (see [`portals::access`]).
    Access(portals::access::Request),
    /// Ask the person which app opens something (see [`portals::app_chooser`]).
    ChooseApp(portals::app_chooser::Request),
    /// An app finished writing a file saved through the picker: copy it back to Android.
    FileSaved { id: String, path: String },
    /// Set Android's wallpaper to the image `name` in the picks directory's `wallpaper` folder
    /// (see [`portals::wallpaper`]); `on` is `background`, `lockscreen` or `both`.
    SetWallpaper { name: String, on: &'static str },
    /// Print the PDF `name` in the picks directory's `print` folder (see [`portals::print`]).
    Print { name: String, title: String },
    /// The sensors something in the guest reads: listen to these and send `sensors` lines.
    SensorsWanted(crate::sensors::Wanted),
    /// A guest-runtime socket address, or null if the desktop has no usable AT-SPI bus.
    AccessibilityBus { address: Option<String> },
}

/// GNOME's accent colors (libadwaita 1.6 / GNOME 47), in `accent-color`'s spelling, with their
/// sRGB values.
const ACCENTS: [(&str, [u8; 3]); 9] = [
    ("blue", [0x35, 0x84, 0xe4]),
    ("teal", [0x21, 0x90, 0xa4]),
    ("green", [0x3a, 0x94, 0x4a]),
    ("yellow", [0xc8, 0x88, 0x00]),
    ("orange", [0xed, 0x5b, 0x00]),
    ("red", [0xe6, 0x2d, 0x42]),
    ("pink", [0xd5, 0x61, 0x99]),
    ("purple", [0x91, 0x41, 0xac]),
    ("slate", [0x6f, 0x83, 0x96]),
];

fn parse_hex(s: &str) -> Option<[u8; 3]> {
    let h = s.strip_prefix('#').unwrap_or(s);
    // #aarrggbb as Android's Color.toHexString-style helpers give it: drop the alpha.
    let h = if h.len() == 8 { &h[2..] } else { h };
    if h.len() != 6 || !h.is_ascii() {
        return None;
    }
    let b = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).ok();
    Some([b(0)?, b(2)?, b(4)?])
}

/// Hue in degrees and saturation (0..1, HSL) of an sRGB color.
fn hue_sat(c: [u8; 3]) -> (f64, f64) {
    let [r, g, b] = c.map(|v| f64::from(v) / 255.0);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let l = (max + min) / 2.0;
    if d < 1e-9 {
        return (0.0, 0.0);
    }
    let s = d / (1.0 - (2.0 * l - 1.0).abs()).max(1e-9);
    let h = if max == r {
        60.0 * (((g - b) / d).rem_euclid(6.0))
    } else if max == g {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    (h, s)
}

/// The GNOME accent nearest to an Android accent: by hue, or `slate` for a greyish one (Material You
/// picks a muted accent from a grey wallpaper).
pub fn nearest_accent(hex: &str) -> Option<&'static str> {
    let c = parse_hex(hex)?;
    let (h, s) = hue_sat(c);
    if s < 0.2 {
        return Some("slate");
    }
    ACCENTS
        .iter()
        .filter(|(n, _)| *n != "slate")
        .map(|(n, v)| {
            let (vh, _) = hue_sat(*v);
            let d = (h - vh).abs();
            (n, d.min(360.0 - d))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(n, _)| *n)
}

/// The settings one [`Appearance`] stands for, as `(schema, key, value)` in GVariant text form.
/// Fields the host didn't send set nothing.
pub fn settings_for(a: &Appearance) -> Vec<(&'static str, &'static str, String)> {
    let mut out = Vec::new();
    if let Some(dark) = a.dark {
        let v = if dark { "'prefer-dark'" } else { "'default'" };
        out.push((INTERFACE, "color-scheme", v.to_string()));
    }
    if let Some(name) = a.accent.as_deref().and_then(nearest_accent) {
        out.push((INTERFACE, "accent-color", format!("'{name}'")));
    }
    if let Some(s) = a.text_scale.filter(|s| s.is_finite()) {
        // GNOME's own range for the key; Android's largest font scale (2.0) fits.
        let s = s.clamp(0.5, 3.0);
        out.push((INTERFACE, "text-scaling-factor", format!("{s:.2}")));
    }
    if let Some(on) = a.animations {
        out.push((INTERFACE, "enable-animations", on.to_string()));
    }
    if let Some(on) = a.high_contrast {
        out.push((A11Y, "high-contrast", on.to_string()));
    }
    if let Some(h24) = a.clock_24h {
        let v = if h24 { "'24h'" } else { "'12h'" };
        out.push((INTERFACE, "clock-format", v.to_string()));
    }
    out
}

/// The same for apps that follow the Settings portal, which takes Android's own accent.
fn appearance_for(a: &Appearance) -> portals::Appearance {
    portals::Appearance {
        dark: a.dark,
        accent: a.accent.as_deref().and_then(parse_hex),
        high_contrast: a.high_contrast,
        animations: a.animations,
        text_scale: a.text_scale,
    }
}

/// GSettings for Android's Do Not Disturb: GNOME's quick-settings toggle and Phosh's are both
/// `show-banners`, off while Do Not Disturb is on. Mirrored notifications still reach Android, which
/// applies its own filter to them.
pub fn do_not_disturb_settings(on: bool) -> Vec<(&'static str, &'static str, String)> {
    vec![(
        "org.gnome.desktop.notifications",
        "show-banners",
        (!on).to_string(),
    )]
}

/// Writes GSettings keys through a `gsettings`-compatible program, skipping what is already set.
pub struct Settings {
    program: String,
    applied: HashMap<(&'static str, &'static str), String>,
    missing: HashSet<(&'static str, &'static str)>,
}

impl Settings {
    pub fn new(program: impl Into<String>) -> Self {
        Settings {
            program: program.into(),
            applied: HashMap::new(),
            missing: HashSet::new(),
        }
    }

    /// The program from `DROIDC_GSETTINGS`, else `gsettings` on PATH.
    pub fn from_env() -> Self {
        Self::new(std::env::var("DROIDC_GSETTINGS").unwrap_or_else(|_| "gsettings".into()))
    }

    /// Sets each key whose value changed. Returns how many were written; failures are reported on
    /// stderr and don't stop the others.
    pub fn apply(&mut self, wanted: &[(&'static str, &'static str, String)]) -> usize {
        let mut n = 0;
        for (schema, key, value) in wanted {
            let k = (*schema, *key);
            if self.missing.contains(&k) || self.applied.get(&k) == Some(value) {
                continue;
            }
            match self.set(schema, key, value) {
                Ok(()) => {
                    self.applied.insert(k, value.clone());
                    n += 1;
                }
                Err(e) => {
                    eprintln!("host-link: warn: {schema} {key}: {e}");
                    // A schema or key this GNOME lacks won't appear later: stop trying it.
                    if e.contains("No such key") || e.contains("No such schema") {
                        self.missing.insert(k);
                    }
                }
            }
        }
        n
    }

    fn set(&self, schema: &str, key: &str, value: &str) -> std::result::Result<(), String> {
        let out = Command::new(&self.program)
            .args(["set", schema, key, value])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("{}: {e}", self.program))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }
}

/// Guest commands waiting on the host, by request id, and the host's stdout they write to.
pub struct Clients {
    out: crate::open::Out,
    pending: Mutex<HashMap<u64, UnixStream>>,
    next: AtomicU64,
}

impl Clients {
    /// `out` is the link's stdout, shared with its other writers one whole line at a time.
    pub fn new(out: crate::open::Out) -> Arc<Self> {
        Arc::new(Clients {
            out,
            pending: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
        })
    }

    /// Writes one line to the host.
    pub fn emit_value(&self, v: &serde_json::Value) -> Result<()> {
        let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
        writeln!(out, "{v}")
            .and_then(|_| out.flush())
            .map_err(|e| Error::internal(format!("stdout: {e}")))
    }

    /// Reads one request from a guest command and passes it to the host, or tells the command why not.
    pub fn accept(self: &Arc<Self>, stream: UnixStream) {
        let mut line = String::new();
        let read = BufReader::new((&stream).take(MAX_REQUEST)).read_line(&mut line);
        let refuse = |mut s: &UnixStream, why: String| {
            let v = serde_json::json!({"kind": "reply", "ok": false, "error": why});
            let _ = writeln!(s, "{v}");
        };
        if let Err(e) = read {
            return refuse(&stream, format!("reading the request: {e}"));
        }
        let mut obj = match serde_json::from_str::<serde_json::Value>(&line) {
            Ok(serde_json::Value::Object(o)) => o,
            _ => return refuse(&stream, "the request isn't a JSON object".into()),
        };
        let kind = obj
            .get("kind")
            .and_then(|k| k.as_str())
            .unwrap_or("")
            .to_string();
        if kind == OPEN_URI {
            return self.open_uri(&stream, obj.get("uri").and_then(|u| u.as_str()));
        }
        if !CLIENT_KINDS.contains(&kind.as_str()) {
            return refuse(&stream, format!("host-link doesn't pass on '{kind}'"));
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        obj.insert("id".into(), id.into());
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, stream);
        if let Err(e) = self.emit_value(&serde_json::Value::Object(obj)) {
            if let Some(s) = self
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id)
            {
                refuse(&s, e.to_string());
            }
        }
        eprintln!("host-link: {kind} request {id} passed to the host");
    }

    /// `droidc open`'s link: written for the host as an `open-uri` line (as the bus method does), then
    /// answered. A scheme Android isn't given is refused, and nothing reaches the host.
    fn open_uri(&self, mut stream: &UnixStream, uri: Option<&str>) {
        let uri = uri.unwrap_or("");
        let reply = if crate::open::allowed(uri).is_none() {
            serde_json::json!({"kind": "reply", "ok": false,
                "error": format!("not opened on Android: only {} links are", crate::open::SCHEMES.join(", "))})
        } else {
            match self.emit_value(&serde_json::json!({"kind": OPEN_URI, "uri": uri})) {
                Ok(()) => serde_json::json!({"kind": "reply", "ok": true}),
                Err(e) => serde_json::json!({"kind": "reply", "ok": false, "error": e.to_string()}),
            }
        };
        let _ = writeln!(stream, "{reply}");
    }

    /// Hands a `progress` or `reply` line from the host to the command waiting on its `id`. A `reply`
    /// ends that request. Returns false if no command waits on it (it gave up, say).
    pub fn route(&self, v: &serde_json::Value) -> bool {
        let Some(id) = v.get("id").and_then(|i| i.as_u64()) else {
            return false;
        };
        let last = v.get("kind").and_then(|k| k.as_str()) == Some("reply");
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let ok = match pending.get(&id) {
            Some(mut s) => writeln!(s, "{v}").is_ok(),
            None => return false,
        };
        if last || !ok {
            pending.remove(&id);
        }
        ok
    }

    /// How many guest commands are waiting.
    pub fn waiting(&self) -> usize {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

/// A socket file a link made, by device and inode: what tells it from one another link made at the
/// same path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Made {
    dev: u64,
    ino: u64,
}

/// The file at `path` as [`Made`], or `None` when nothing is there.
fn made(path: &str) -> Option<Made> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).ok().map(|m| Made {
        dev: m.dev(),
        ino: m.ino(),
    })
}

/// Binds `path` and serves guest commands there until the process ends, one thread per command.
/// `replace` first removes what is there (a stale socket, or an older link's: the newest link takes
/// over); without it a path already taken fails.
fn bind(path: &str, clients: Arc<Clients>, replace: bool) -> Result<Made> {
    use std::os::unix::fs::PermissionsExt;
    if replace {
        let _ = std::fs::remove_file(path);
    }
    let listener = UnixListener::bind(path).map_err(|e| Error::internal(format!("{path}: {e}")))?;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    let ours =
        made(path).ok_or_else(|| Error::internal(format!("{path}: gone right after bind")))?;
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let c = Arc::clone(&clients);
            std::thread::spawn(move || c.accept(stream));
        }
    });
    Ok(ours)
}

/// Listens for guest commands at `path` until the process ends, one thread per command. A socket file
/// already there (a stale one, or an older link's) is replaced. Returns the file made.
pub fn listen(path: &str, clients: Arc<Clients>) -> Result<Made> {
    bind(path, clients, true)
}

/// While the link runs, every `every`: when nothing is at `path` any more (another link that took it
/// over ended, or something removed it), binds it again, so guest commands always have a link to reach.
/// A socket another link made there is left alone. `mine` is the file this link made last.
pub fn keep(
    path: String,
    clients: Arc<Clients>,
    mine: Arc<Mutex<Option<Made>>>,
    every: std::time::Duration,
) {
    std::thread::spawn(move || {
        // Said once, not every round, while binding keeps failing the same way.
        let mut last_warning = String::new();
        loop {
            std::thread::sleep(every);
            if made(&path).is_some() {
                continue;
            }
            match bind(&path, Arc::clone(&clients), false) {
                Ok(m) => {
                    *mine.lock().unwrap_or_else(|e| e.into_inner()) = Some(m);
                    last_warning.clear();
                    eprintln!("host-link: nothing listened at {path}; listening there again");
                }
                // Another link bound it first.
                Err(_) if made(&path).is_some() => {}
                Err(e) => {
                    let w = e.to_string();
                    if w != last_warning {
                        eprintln!("host-link: warn: no socket for guest commands: {w}");
                        last_warning = w;
                    }
                }
            }
        }
    });
}

/// Removes the socket at `path` if it is the one `mine` says this link made, never one another link
/// made after it. Returns whether it was removed.
pub fn release(path: &str, mine: Option<Made>) -> bool {
    mine.is_some() && made(path) == mine && std::fs::remove_file(path).is_ok()
}

fn screen_on() -> bool {
    true
}

/// The link's state between lines.
pub struct Link {
    pub settings: Settings,
    /// The UPower stand-in, when there is a system bus to serve it on.
    pub upower: Option<crate::upower::Server>,
    /// The power-profiles-daemon stand-in, likewise.
    pub power_profiles: Option<crate::power_profiles::Server>,
    /// The low-memory-monitor stand-in, likewise.
    pub memory: Option<crate::memory::Server>,
    /// Kept so the location stand-in keeps serving.
    pub geoclue: Option<crate::geoclue::Server>,
    /// Kept so the Bluetooth stand-in keeps serving.
    pub bluez: Option<crate::bluez::Server>,
    /// Kept so the modem stand-in keeps serving.
    pub modem: Option<crate::modem::Server>,
    /// Kept so the fingerprint stand-in keeps serving, and to hand it the host's answers.
    pub fprint: Option<crate::fprint::Server>,
    /// The Secret Service stand-in, to hand it the host's index and answers.
    pub secrets: Option<crate::secrets::Server>,
    /// The NetworkManager stand-in, likewise.
    pub network: Option<crate::network::Server>,
    /// The system bus, for login1's lock and idle hints.
    pub system: Option<zbus::blocking::Connection>,
    /// The iio-sensor-proxy stand-in, likewise.
    pub sensors: Option<crate::sensors::Server>,
    /// The notification mirror, once it runs.
    pub notifications: Option<Arc<Mirror>>,
    /// Guest commands waiting on the host; none when the link has no socket (tests).
    pub clients: Option<Arc<Clients>>,
    /// The portals, whose apps wait on the person's answers.
    pub portals: Option<Arc<portals::Backend>>,
    /// Where the guest's user dirs and bookmarks are, for `storage` lines; none without a home.
    pub storage: Option<crate::storage::Files>,
    accessibility_requests: Option<Box<dyn Fn(AccessibilityRequest) + Send + Sync>>,
    /// Android's Do Not Disturb, for the desktop's own switch.
    dnd: Arc<crate::dnd::Android>,
    /// The host's file for it, until the switch is followed; none in tests.
    dnd_file: Option<std::path::PathBuf>,
}

impl Link {
    pub fn new(settings: Settings) -> Self {
        Link {
            settings,
            dnd: Arc::default(),
            dnd_file: None,
            upower: None,
            power_profiles: None,
            memory: None,
            geoclue: None,
            bluez: None,
            modem: None,
            fprint: None,
            secrets: None,
            network: None,
            system: None,
            sensors: None,
            notifications: None,
            clients: None,
            portals: None,
            storage: crate::storage::Files::from_env(),
            accessibility_requests: None,
        }
    }

    /// Hands the host's answer to question `id` of `kind` to the app that waits on it.
    fn answer(&self, kind: &str, id: &str, answer: Answer) {
        if !self.portals.as_ref().is_some_and(|b| b.answer(answer)) {
            eprintln!("host-link: warn: the answer to a {kind} question ({id}) nobody waits on");
        }
    }

    fn mirror(&self) -> std::result::Result<&Mirror, String> {
        self.notifications
            .as_deref()
            .ok_or_else(|| "notifications aren't mirrored".to_string())
    }

    /// Acts on one line from the host. Unknown or malformed lines are reported, not fatal.
    pub fn handle_line(&mut self, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
            if matches!(
                v.get("kind").and_then(|k| k.as_str()),
                Some("reply" | "progress")
            ) {
                let routed = self.clients.as_ref().is_some_and(|c| c.route(&v));
                if !routed {
                    eprintln!("host-link: warn: an answer for a request nobody waits on");
                }
                return;
            }
        }
        match serde_json::from_str::<HostMsg>(line) {
            Ok(HostMsg::Appearance(a)) => {
                if let Some(p) = &self.portals {
                    p.set_appearance(appearance_for(&a));
                }
                let n = self.settings.apply(&settings_for(&a));
                if n > 0 {
                    eprintln!("host-link: appearance: {n} setting(s) changed");
                }
            }
            Ok(HostMsg::ScreenLock { by_android: true }) => {
                let n = self.settings.apply(&crate::awake::android_locks_settings());
                if n > 0 {
                    eprintln!("host-link: screen lock: left to Android ({n} setting(s) changed)");
                }
            }
            Ok(HostMsg::ScreenLock { by_android: false }) => {}
            Ok(HostMsg::LockState { locked, screen_on }) => {
                if let Some(p) = &self.portals {
                    p.set_locked(locked || !screen_on);
                }
                if let Some(Err(e)) = self
                    .system
                    .as_ref()
                    .map(|c| crate::login1::set_hints(c, locked, screen_on))
                {
                    eprintln!("host-link: warn: lock state: {e}");
                }
            }
            Ok(HostMsg::DoNotDisturb { on }) => {
                self.dnd.set(on);
                // Followed from the first word of Android's state on: before it nothing would be sent.
                if let Some(file) = self.dnd_file.take() {
                    crate::dnd::start(self.dnd.clone(), file);
                }
                if self.settings.apply(&do_not_disturb_settings(on)) > 0 {
                    let state = if on { "on" } else { "off" };
                    eprintln!("host-link: do not disturb: {state}");
                }
            }
            Ok(HostMsg::Battery(b)) => {
                if let Some(Err(e)) = self.upower.as_ref().map(|u| u.set(&b)) {
                    eprintln!("host-link: warn: battery: {e}");
                }
            }
            Ok(HostMsg::PowerSave { on }) => {
                if let Some(p) = &self.power_profiles {
                    p.set(on);
                }
            }
            Ok(HostMsg::Memory { level }) => {
                if let Some(Err(e)) = self.memory.as_ref().map(|m| m.warn(level)) {
                    eprintln!("host-link: warn: memory: {e}");
                }
            }
            Ok(HostMsg::Network(n)) => {
                if let Some(Err(e)) = self.network.as_ref().map(|s| s.set(&n)) {
                    eprintln!("host-link: warn: network: {e}");
                }
            }
            Ok(HostMsg::Sensors(r)) => {
                if let Some(Err(e)) = self.sensors.as_ref().map(|s| s.set(&r)) {
                    eprintln!("host-link: warn: sensors: {e}");
                }
            }
            Ok(HostMsg::NotificationAction { key, action, text }) => {
                let r = match (crate::notifications::portal_of(&key), &self.portals) {
                    (Some((app_id, id)), Some(portals)) => {
                        let button = action.as_deref().map(str::parse).transpose();
                        let done = button.is_ok_and(|b| {
                            portals.notification_action(app_id, id, b, text.as_deref())
                        });
                        done.then_some(())
                            .ok_or_else(|| format!("{key}: no such notification"))
                    }
                    _ => self
                        .mirror()
                        .and_then(|m| m.activate(&key, action.as_deref(), text.as_deref())),
                };
                if let Err(e) = r {
                    eprintln!("host-link: warn: notification action: {e}");
                }
            }
            Ok(HostMsg::NotificationClosed { key, reason }) => {
                if let (Some((app_id, id)), Some(portals)) =
                    (crate::notifications::portal_of(&key), &self.portals)
                {
                    // Android's timeout is not the guest's, and we know what the app withdrew.
                    if !matches!(reason.as_deref(), Some("expired" | "app")) {
                        portals.notification_dismissed(app_id, id);
                    }
                } else if let Err(e) = self
                    .mirror()
                    .and_then(|m| m.dismiss(&key, reason.as_deref()))
                {
                    eprintln!("host-link: warn: closing {key}: {e}");
                }
            }
            Ok(HostMsg::FileChooserResult(a)) => {
                self.answer("file chooser", &a.id.clone(), Answer::ChooseFiles(a));
            }
            Ok(HostMsg::AccessResult(a)) => {
                self.answer("access", &a.id.clone(), Answer::Access(a));
            }
            Ok(HostMsg::ChooseAppResult(a)) => {
                self.answer("app chooser", &a.id.clone(), Answer::ChooseApp(a));
            }
            Ok(HostMsg::UserVerified { id, ok }) => {
                if !self.fprint.as_ref().is_some_and(|f| f.answer(&id, ok)) {
                    eprintln!("host-link: warn: a verification answer ({id}) nobody waits on");
                }
            }
            Ok(HostMsg::SecretsIndex { index }) => {
                if let Some(s) = &self.secrets {
                    s.set_index(index.as_deref());
                }
            }
            Ok(HostMsg::SecretsUnlocked { id, ok, data }) => {
                if !self
                    .secrets
                    .as_ref()
                    .is_some_and(|s| s.unlocked(&id, ok, data.as_deref()))
                {
                    eprintln!("host-link: warn: a saved-passwords answer ({id}) nobody waits on");
                }
            }
            Ok(HostMsg::Storage(st)) => self.storage(&st),
            Ok(HostMsg::AccessibilityBus) => {
                if let Some(request) = &self.accessibility_requests {
                    request(AccessibilityRequest::Address);
                }
            }
            Ok(HostMsg::ScreenReader { enabled }) => {
                if let Some(request) = &self.accessibility_requests {
                    request(AccessibilityRequest::ScreenReader(enabled));
                }
            }
            Err(e) => eprintln!("host-link: warn: skipped a line from the host: {e}"),
        }
    }

    fn storage(&self, line: &crate::storage::Storage) {
        let Some(files) = &self.storage else {
            eprintln!("host-link: warn: storage: HOME is not set; user dirs left alone");
            return;
        };
        match crate::storage::apply(files, line) {
            Ok(a) => {
                for w in &a.warnings {
                    eprintln!("host-link: warn: storage: {w}");
                }
                if a.user_dirs + a.bookmarks > 0 {
                    eprintln!(
                        "host-link: storage: {} volume(s); {} user dir(s) and {} bookmark(s) changed",
                        line.volumes.len(),
                        a.user_dirs,
                        a.bookmarks
                    );
                }
            }
            Err(e) => eprintln!("host-link: warn: storage: {e}"),
        }
    }
}

fn emit(out: &mut (impl Write + ?Sized), msg: &GuestMsg) -> Result<()> {
    let line = serde_json::to_string(msg).map_err(|e| Error::internal(e.to_string()))?;
    writeln!(out, "{line}")
        .and_then(|_| out.flush())
        .map_err(|e| Error::internal(format!("stdout: {e}")))
}

/// The container's system bus (`DBUS_SYSTEM_BUS_ADDRESS`, set by the supervisor).
fn system_bus() -> Result<zbus::blocking::Connection> {
    let addr = std::env::var("DBUS_SYSTEM_BUS_ADDRESS")
        .ok()
        .filter(|a| !a.is_empty())
        .ok_or_else(|| Error::not_found("no system bus (DBUS_SYSTEM_BUS_ADDRESS is not set)"))?;
    zbus::blocking::connection::Builder::address(addr.as_str())
        .and_then(|b| b.build())
        .map_err(|e| Error::internal(format!("system bus: {e}")))
}

/// Keeps Evolution Data Server's source for Android's calendar in step with whether the host gives
/// one (see [`crate::calendar`]): now, and every half minute, since the person can allow or take
/// back the calendar while the desktop runs.
fn follow_calendar() {
    let Some(config) = crate::calendar::config_home() else {
        return;
    };
    let spawned = std::thread::Builder::new()
        .name("calendar".into())
        .spawn(move || {
            let mut contacts = crate::contacts::State::default();
            let mut bus: Option<zbus::blocking::Connection> = None;
            let mut refused = 0;
            loop {
                let calendar = std::path::Path::new(crate::calendar::FILE);
                if let Err(e) = crate::calendar::sync(&config, calendar) {
                    eprintln!("host-link: warn: calendar: {e}");
                    return;
                }
                // Contacts too (see [`crate::contacts`]); a book that keeps refusing is left alone.
                if refused < 5 {
                    bus = bus.or_else(|| zbus::blocking::Connection::session().ok());
                    if let Some(bus) = &bus {
                        let file = std::path::Path::new(crate::contacts::FILE);
                        match crate::contacts::sync(bus, &config, file, &mut contacts) {
                            Ok(_) => refused = 0,
                            Err(e) => {
                                refused += 1;
                                eprintln!("host-link: warn: {e}");
                            }
                        }
                    }
                }
                std::thread::sleep(std::time::Duration::from_secs(30));
            }
        });
    if let Err(e) = spawned {
        eprintln!("host-link: warn: calendar: {e}");
    }
}

/// Registers the FileChooser backend and, when that changed anything or `restart` is set (a new
/// document store), restarts a running xdg-desktop-portal, which reads its configuration and asks for
/// the document portal's mount point only when it starts.
fn register_portals(restart: bool, backend: &portals::Backend) {
    let Some((data, config)) = crate::open::xdg_dirs() else {
        eprintln!("host-link: warn: file chooser: HOME is not set; not registered");
        return;
    };
    let desktops = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let reg = backend.registration(&registration::portal_dirs());
    let changed = match registration::install_backend(&data, &config, &desktops, &reg) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("host-link: warn: file chooser: {e}");
            return;
        }
    };
    let legacy = legacy_portal_dir(&data, &config, &desktops, &reg);
    if !(changed || restart || legacy) {
        return;
    }
    let systemctl = |args: &[&str]| {
        Command::new("systemctl")
            .arg("--user")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    if legacy {
        systemctl(&["daemon-reload"]);
    }
    // Outside a session the portal runs in a unit of droidc's (#399).
    let session = zbus::blocking::Connection::session()
        .and_then(|c| crate::portal_start::in_session(&c))
        .unwrap_or(false);
    let unit = if session {
        PORTAL.to_string()
    } else {
        crate::portal_start::outside_session_name(PORTAL)
    };
    let bundled =
        || zbus::blocking::Connection::session().is_ok_and(|c| crate::portal_bundle::stop(&c));
    if restart_portal(&systemctl, &unit) || bundled() {
        eprintln!("host-link: file chooser: registered");
    } else {
        eprintln!("host-link: file chooser: registered; the portal sees it when it starts");
    }
}

/// The portal frontend, which `droidc supervise` gives no start limit (see its `PORTAL_FRONTEND`).
const PORTAL: &str = "xdg-desktop-portal.service";

/// Restarts a running portal (its `unit`) so it reads what changed, and starts one that had failed: it
/// exits when it starts before the document store (no document portal) and, as systemd sends no
/// reply to the bus for a start that fails once its job runs, dbus-daemon keeps the activation
/// pending and the apps that asked wait on it (#305). Starting it takes the name and answers them.
/// `systemctl` says whether a `systemctl --user` command succeeded.
fn restart_portal(systemctl: &dyn Fn(&[&str]) -> bool, unit: &str) -> bool {
    if systemctl(&["is-failed", unit]) {
        systemctl(&["reset-failed", unit]);
        return systemctl(&["start", unit]);
    }
    systemctl(&["try-restart", unit])
}

/// Points an xdg-desktop-portal too old to read `$XDG_DATA_HOME` at a directory that includes droidc
/// (see [`registration::install_legacy_dir`]). Returns whether its unit changed.
fn legacy_portal_dir(
    data: &std::path::Path,
    config: &std::path::Path,
    desktops: &str,
    reg: &registration::Registration,
) -> bool {
    let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) else {
        return false;
    };
    let version = registration::installed_version();
    let needed = registration::needs_legacy_dir(version);
    let dirs = registration::config_search_dirs(data, config);
    let system = std::path::Path::new("/usr/share/xdg-desktop-portal/portals");
    match registration::install_legacy_dir(
        std::path::Path::new(&runtime),
        &dirs,
        system,
        desktops,
        reg,
        needed,
    ) {
        Ok(changed) => {
            if changed && needed {
                if let Some((a, b, c)) = version {
                    eprintln!(
                        "host-link: file chooser: xdg-desktop-portal {a}.{b}.{c} reads portals from \
                         /usr/share only; gave it a directory that includes droidc"
                    );
                }
            }
            changed
        }
        Err(e) => {
            eprintln!("host-link: warn: file chooser: older portal: {e}");
            false
        }
    }
}

/// Serves [`portals::documents`] where the real document portal can't mount FUSE.
fn start_documents(backend: &portals::Backend) -> Option<zbus::blocking::Connection> {
    use portals::documents;
    if !documents::wanted() {
        return None;
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from);
    let store = documents::Store::new(&files_dir(), runtime.as_deref(), backend.on_move())
        .and_then(|s| {
            s.prune(portals::file_chooser::KEEP);
            documents::serve(s)
        });
    match store {
        Ok((conn, true)) => {
            eprintln!("host-link: documents: serving picks to Flatpak apps without FUSE");
            Some(conn)
        }
        Ok((conn, false)) => {
            eprintln!(
                "host-link: warn: documents: another document portal keeps {}; this one answers \
                 if it goes",
                documents::BUS_NAME
            );
            Some(conn)
        }
        Err(e) => {
            eprintln!("host-link: warn: documents: {e}");
            None
        }
    }
}

/// Writes one line to the host, from any thread.
pub type SendLine = Arc<dyn Fn(&GuestMsg) -> Result<()> + Send + Sync>;

/// A separate worker for AT-SPI discovery keeps the stdin loop available for other host messages.
fn accessibility_requests(send: SendLine) -> impl Fn(AccessibilityRequest) + Send + Sync {
    use std::sync::Condvar;

    /// What the worker owes the host. Address requests coalesce into one flag, and the screen
    /// reader keeps only its latest value, so a burst of lines never queues up.
    #[derive(Default)]
    struct Wanted {
        address: bool,
        /// Set when the screen reader changed since the worker last wrote it.
        changed: bool,
        /// The latest state the host sent. Written again with every address request, because a
        /// restarted desktop starts with the flags off.
        screen_reader: bool,
        /// The worker could not start; answer requests directly.
        gone: bool,
    }

    let shared = Arc::new((Mutex::new(Wanted::default()), Condvar::new()));
    let reply = move |address| {
        if let Err(e) = send(&GuestMsg::AccessibilityBus { address }) {
            eprintln!("host-link: warn: accessibility: {e}");
        }
    };
    let worker_reply = reply.clone();
    let worker_shared = shared.clone();
    if let Err(e) = std::thread::Builder::new()
        .name("host-link-at-spi".into())
        .spawn(move || {
            let (state, wake) = &*worker_shared;
            loop {
                let (address, screen_reader) = {
                    let mut wanted = state.lock().unwrap_or_else(|e| e.into_inner());
                    while !wanted.address && !wanted.changed {
                        wanted = wake.wait(wanted).unwrap_or_else(|e| e.into_inner());
                    }
                    let take = (wanted.address, wanted.screen_reader);
                    wanted.address = false;
                    wanted.changed = false;
                    take
                };
                let found = crate::accessibility::desktop_address(screen_reader);
                if address {
                    worker_reply(found);
                }
            }
        })
    {
        eprintln!("host-link: warn: accessibility worker: {e}");
        shared.0.lock().unwrap_or_else(|e| e.into_inner()).gone = true;
    }
    // One pending request is sufficient to refresh the address when a query is already running.
    move |request| {
        let (state, wake) = &*shared;
        let mut wanted = state.lock().unwrap_or_else(|e| e.into_inner());
        match request {
            AccessibilityRequest::Address if wanted.gone => {
                drop(wanted);
                reply(None);
                return;
            }
            AccessibilityRequest::Address => wanted.address = true,
            AccessibilityRequest::ScreenReader(on) => {
                wanted.screen_reader = on;
                wanted.changed = true;
            }
        }
        wake.notify_one();
    }
}

/// Runs the link until stdin closes. Returns the exit code.
pub fn run() -> Result<i32> {
    // A closed stdout must surface as a write error, not kill us.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    let out: crate::open::Out = Arc::new(Mutex::new(Box::new(std::io::stdout())));
    let mut link = Link::new(Settings::from_env());

    // Links: the bus method writes `open-uri` lines through the same stdout.
    match crate::open::install_handler() {
        Ok(took) if !took.is_empty() => {
            eprintln!("host-link: links: now the default for {}", took.join(", "))
        }
        Ok(_) => {}
        Err(e) => eprintln!("host-link: warn: links: no handler: {e}"),
    }
    let send: SendLine = {
        let out = out.clone();
        Arc::new(move |m: &GuestMsg| {
            let mut o = out
                .lock()
                .map_err(|_| Error::internal("stdout lock poisoned"))?;
            emit(&mut *o, m)
        })
    };
    let sink: crate::open::Sink = {
        let send = send.clone();
        Arc::new(move |uri: &str| {
            send(&GuestMsg::OpenUri {
                uri: uri.to_string(),
            })
        })
    };
    let bus = match crate::open::serve(sink) {
        Ok(c) => Some(c),
        Err(e) => {
            eprintln!("host-link: warn: links: {e}");
            None
        }
    };

    // Battery, power mode, network and sensors: UPower, power-profiles-daemon, NetworkManager and
    // iio-sensor-proxy on the container's system bus, unless the real services are there.
    match system_bus() {
        Ok(conn) => {
            link.upower = crate::upower::Server::serve(conn.clone())
                .map_err(|e| eprintln!("host-link: warn: battery: {e}"))
                .ok();
            link.system = Some(conn.clone());
            link.power_profiles = crate::power_profiles::Server::serve(conn.clone())
                .map_err(|e| eprintln!("host-link: warn: power mode: {e}"))
                .ok();
            link.memory = crate::memory::Server::serve(conn.clone())
                .map_err(|e| eprintln!("host-link: warn: memory: {e}"))
                .ok();
            follow_calendar();
            // Location: GeoClue from the host's files, on a connection of its own.
            link.geoclue = system_bus()
                .and_then(|c| crate::geoclue::Server::serve(c, crate::geoclue::FILES.into()))
                .map_err(|e| eprintln!("host-link: warn: location: {e}"))
                .ok();
            // Bluetooth: what the phone is paired with, where the host says. Its own connection, for
            // its object manager on /. Nothing to say (not allowed) is the usual case, so no warning.
            if crate::bluez::read(std::path::Path::new(crate::bluez::FILES)).is_some() {
                link.bluez = system_bus()
                    .and_then(|c| crate::bluez::Server::serve(c, crate::bluez::FILES.into()))
                    .map_err(|e| eprintln!("host-link: warn: bluetooth: {e}"))
                    .ok();
            }
            // Fingerprint: Android's own confirmation, asked for over the link.
            link.fprint = system_bus()
                .and_then(|c| {
                    let send = send.clone();
                    let ask: crate::fprint::Ask = Arc::new(move |id: &str| {
                        send(&GuestMsg::VerifyUser { id: id.to_string() })
                    });
                    crate::fprint::Server::serve(c, ask)
                })
                .map_err(|e| eprintln!("host-link: warn: fingerprint: {e}"))
                .ok();
            // The phone's operator and signal, where the host says; as quiet as Bluetooth without.
            if crate::modem::read(std::path::Path::new(crate::modem::FILES)).is_some() {
                link.modem = system_bus()
                    .and_then(|c| {
                        let send = send.clone();
                        let dial: crate::modem::Dial = Arc::new(move |uri: &str| {
                            send(&GuestMsg::OpenUri {
                                uri: uri.to_string(),
                            })
                        });
                        crate::modem::Server::serve(c, crate::modem::FILES.into(), Some(dial))
                    })
                    .map_err(|e| eprintln!("host-link: warn: modem: {e}"))
                    .ok();
            }
            // Its own connection: its object manager on /org/freedesktop lists only its objects.
            link.network = system_bus()
                .and_then(crate::network::Server::serve)
                .map_err(|e| eprintln!("host-link: warn: network: {e}"))
                .ok();
            let wanted: crate::sensors::Notify = {
                let send = send.clone();
                Arc::new(move |w| {
                    if let Err(e) = send(&GuestMsg::SensorsWanted(w)) {
                        eprintln!("host-link: warn: sensors: {e}");
                    }
                })
            };
            link.sensors = crate::sensors::Server::serve(conn, wanted)
                .map_err(|e| eprintln!("host-link: warn: sensors: {e}"))
                .ok();
        }
        Err(e) => eprintln!("host-link: warn: battery, power mode, network and sensors: {e}"),
    }

    // Guest commands (`droidc adb`): requests on a socket in /run, answers routed back by id.
    let clients = Clients::new(out.clone());
    let path = socket_path();
    let mine = Arc::new(Mutex::new(None));
    match listen(&path, Arc::clone(&clients)) {
        Ok(m) => *mine.lock().unwrap_or_else(|e| e.into_inner()) = Some(m),
        Err(e) => eprintln!("host-link: warn: no socket for guest commands yet: {e}"),
    }
    keep(
        path.clone(),
        Arc::clone(&clients),
        Arc::clone(&mine),
        KEEP_EVERY,
    );
    link.clients = Some(clients);

    // The portals: what apps ask xdg-desktop-portal for, done by Android.
    let answers = std::env::var(ANSWERS_ENV).unwrap_or_default();
    let awake = Arc::new(crate::awake::Held::default());
    let host = Arc::new(LinkHost::new(send.clone(), &answers, Arc::clone(&awake)));
    let backend = Arc::new(portals::Backend::new(host, files_dir()));
    // Before the portal restarts: a document portal without FUSE, so Flatpak apps see the picks.
    let documents_bus = start_documents(&backend);
    // Also when the store only waits in line: a portal that failed before any document portal
    // answered is started again either way.
    let restart = documents_bus.is_some();
    match backend.serve() {
        Ok(()) => {
            register_portals(restart, &backend);
            link.portals = Some(backend);
        }
        Err(e) => eprintln!("host-link: warn: portals: {e}"),
    }

    // Saved passwords: kept by the host, on a session-bus connection of their own. A keyring that
    // has the name keeps it.
    link.secrets = zbus::blocking::Connection::session()
        .map_err(|e| Error::internal(format!("session bus: {e}")))
        .and_then(|c| {
            let send = send.clone();
            let host: crate::secrets::Host = Arc::new(move |ask| {
                send(&match ask {
                    crate::secrets::Ask::Unlock { id } => GuestMsg::SecretsUnlock { id },
                    crate::secrets::Ask::Save { index, data } => {
                        GuestMsg::SecretsSave { index, data }
                    }
                })
            });
            crate::secrets::Server::serve(c, host)
        })
        .map_err(|e| eprintln!("host-link: warn: saved passwords: {e}"))
        .ok();

    send(&GuestMsg::Ready {
        version: crate::VERSION,
        protocol: crate::HOST_LINK_PROTOCOL,
        capabilities: crate::notifications::CAPABILITIES,
    })?;
    if link.secrets.is_some() {
        send(&GuestMsg::SecretsOpen)?;
    }
    // Notifications: a bus monitor whose lines share stdout with ours, after `ready`.
    let portal = link.portals.as_ref().and_then(|p| p.unique_name());
    link.notifications = Some(crate::notifications::start(out.clone(), portal));
    // A container without a shell has no notification server for the monitor to read: be one.
    crate::notify_fallback::start();
    // Keep-awake: follows gnome-session's idle inhibitors, on the same connection. After `ready`, so
    // that line always comes first.
    if let Some(conn) = bus.clone() {
        let send = send.clone();
        let watched = crate::awake::watch(conn, move |on| {
            let tell = |on| send(&GuestMsg::KeepAwake { on });
            if let Err(e) = awake.set(crate::awake::Source::Session, on, tell) {
                eprintln!("host-link: warn: keep-awake: {e}");
            }
        });
        if let Err(e) = watched {
            eprintln!("host-link: warn: keep-awake: {e}");
        }
    }
    // Haptics for phone shells, on the same connection (kept in `bus`).
    if let Some(conn) = &bus {
        if let Err(e) = crate::feedback::serve(conn, crate::feedback::FILE.into()) {
            eprintln!("host-link: warn: haptics: {e}");
        }
    }
    link.dnd_file = Some(crate::dnd::FILE.into());
    link.accessibility_requests = Some(Box::new(accessibility_requests(send)));
    eprintln!("host-link: ready");
    for line in std::io::stdin().lock().lines() {
        match line {
            Ok(l) => link.handle_line(&l),
            Err(e) => return Err(Error::internal(format!("stdin: {e}"))),
        }
    }
    eprintln!("host-link: the host closed the link");
    release(&path, *mine.lock().unwrap_or_else(|e| e.into_inner()));
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Runs [`restart_portal`] against a unit whose `is-failed` answers `failed` and whose other
    /// commands all succeed (or all fail when `ok` is false); returns what it ran and its result.
    fn portal_commands(failed: bool, ok: bool) -> (Vec<String>, bool) {
        let ran = RefCell::new(Vec::new());
        let result = restart_portal(
            &|args: &[&str]| {
                ran.borrow_mut().push(args.join(" "));
                if args[0] == "is-failed" {
                    failed
                } else {
                    ok
                }
            },
            PORTAL,
        );
        (ran.into_inner(), result)
    }

    #[test]
    fn a_running_portal_is_restarted_and_a_stopped_one_left_alone() {
        let (ran, result) = portal_commands(false, true);
        assert_eq!(
            ran,
            [
                "is-failed xdg-desktop-portal.service",
                "try-restart xdg-desktop-portal.service"
            ]
        );
        assert!(result);
        assert!(
            !portal_commands(false, false).1,
            "no systemd: not restarted"
        );
    }

    #[test]
    fn a_failed_portal_is_cleared_and_started() {
        // The start limit counts against a start until the failure is reset.
        let (ran, result) = portal_commands(true, true);
        assert_eq!(
            ran,
            [
                "is-failed xdg-desktop-portal.service",
                "reset-failed xdg-desktop-portal.service",
                "start xdg-desktop-portal.service"
            ]
        );
        assert!(result);
    }

    #[test]
    fn accents_map_to_the_nearest_gnome_accent() {
        // GNOME's own colors map to themselves.
        for (name, c) in ACCENTS {
            let hex = format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2]);
            assert_eq!(nearest_accent(&hex), Some(name), "{hex}");
        }
        // Material You samples.
        assert_eq!(nearest_accent("#6750A4"), Some("purple"));
        assert_eq!(nearest_accent("#006A6A"), Some("teal"));
        assert_eq!(nearest_accent("#B3261E"), Some("red"));
        assert_eq!(nearest_accent("#5B6B7A"), Some("slate"));
        assert_eq!(nearest_accent("#ff6750a4"), Some("purple"));
        assert_eq!(nearest_accent("not a color"), None);
    }

    #[test]
    fn appearance_becomes_gsettings() {
        let a: HostMsg = serde_json::from_str(
            r##"{"kind":"appearance","dark":true,"accent":"#3584e4","text_scale":1.15,"animations":false,"high_contrast":false,"clock_24h":false}"##,
        )
        .unwrap();
        let HostMsg::Appearance(a) = a else {
            panic!("{a:?}")
        };
        let s = settings_for(&a);
        assert_eq!(
            s,
            vec![
                (INTERFACE, "color-scheme", "'prefer-dark'".into()),
                (INTERFACE, "accent-color", "'blue'".into()),
                (INTERFACE, "text-scaling-factor", "1.15".into()),
                (INTERFACE, "enable-animations", "false".into()),
                (A11Y, "high-contrast", "false".into()),
                (INTERFACE, "clock-format", "'12h'".into()),
            ]
        );
        // Only what was sent.
        let s = settings_for(&Appearance {
            dark: Some(false),
            text_scale: Some(9.0),
            clock_24h: Some(true),
            ..Default::default()
        });
        assert_eq!(
            s,
            vec![
                (INTERFACE, "color-scheme", "'default'".into()),
                (INTERFACE, "text-scaling-factor", "3.00".into()),
                (INTERFACE, "clock-format", "'24h'".into()),
            ]
        );
    }

    #[test]
    fn sensor_lines_parse_both_ways() {
        let m: HostMsg =
            serde_json::from_str(r#"{"kind":"sensors","orientation":"normal","light":42.0}"#)
                .unwrap();
        let HostMsg::Sensors(r) = m else {
            panic!("{m:?}")
        };
        assert_eq!(r.orientation.as_deref(), Some("normal"));
        assert_eq!(r.light, Some(42.0));
        // No stand-in served: the line is taken and dropped.
        Link::new(Settings::new("true")).handle_line(r#"{"kind":"sensors","has_proximity":true}"#);
        let w = GuestMsg::SensorsWanted(crate::sensors::Wanted {
            light: true,
            ..Default::default()
        });
        assert_eq!(
            serde_json::to_string(&w).unwrap(),
            r#"{"kind":"sensors-wanted","accelerometer":false,"light":true,"proximity":false}"#
        );
    }

    #[test]
    fn power_save_lines_parse() {
        let m: HostMsg = serde_json::from_str(r#"{"kind":"power-save","on":true}"#).unwrap();
        assert!(matches!(m, HostMsg::PowerSave { on: true }), "{m:?}");
        // No stand-in served: the line is taken and dropped.
        Link::new(Settings::new("true")).handle_line(r#"{"kind":"power-save","on":false}"#);
    }

    #[test]
    fn lock_state_lines_parse() {
        let m: HostMsg = serde_json::from_str(r#"{"kind":"lock-state","locked":true}"#).unwrap();
        assert!(
            matches!(
                m,
                HostMsg::LockState {
                    locked: true,
                    screen_on: true
                }
            ),
            "{m:?}"
        );
        let m: HostMsg =
            serde_json::from_str(r#"{"kind":"lock-state","locked":false,"screen_on":false}"#)
                .unwrap();
        assert!(matches!(
            m,
            HostMsg::LockState {
                locked: false,
                screen_on: false
            }
        ));
        // No system bus: taken and dropped.
        Link::new(Settings::new("true")).handle_line(r#"{"kind":"lock-state","locked":true}"#);
    }

    #[test]
    fn do_not_disturb_hides_banners() {
        let m: HostMsg = serde_json::from_str(r#"{"kind":"do-not-disturb","on":true}"#).unwrap();
        assert_eq!(m, HostMsg::DoNotDisturb { on: true });
        assert_eq!(
            do_not_disturb_settings(true),
            vec![(
                "org.gnome.desktop.notifications",
                "show-banners",
                "false".to_string()
            )]
        );
        assert_eq!(do_not_disturb_settings(false)[0].2, "true");
    }

    #[test]
    fn notification_closed_carries_an_optional_reason() {
        let m: HostMsg =
            serde_json::from_str(r#"{"kind":"notification-closed","key":"fdo:1"}"#).unwrap();
        assert_eq!(
            m,
            HostMsg::NotificationClosed {
                key: "fdo:1".into(),
                reason: None
            }
        );
        let m: HostMsg = serde_json::from_str(
            r#"{"kind":"notification-closed","key":"fdo:1","reason":"expired","extra":1}"#,
        )
        .unwrap();
        assert_eq!(
            m,
            HostMsg::NotificationClosed {
                key: "fdo:1".into(),
                reason: Some("expired".into())
            }
        );
    }

    #[test]
    fn ready_lists_what_notifications_can_carry() {
        let line = serde_json::to_value(GuestMsg::Ready {
            version: "v",
            protocol: 1,
            capabilities: crate::notifications::CAPABILITIES,
        })
        .unwrap();
        assert_eq!(line["kind"], "ready");
        assert_eq!(line["protocol"], 1);
        let caps: Vec<&str> = line["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c.as_str().unwrap())
            .collect();
        for want in ["notify-progress", "notify-tags", "notify-closed-reason"] {
            assert!(caps.contains(&want), "{want}");
        }
    }

    #[test]
    fn screen_reader_state_reaches_the_accessibility_worker() {
        let m: HostMsg =
            serde_json::from_str(r#"{"kind":"screen-reader","enabled":true,"x":1}"#).unwrap();
        assert_eq!(m, HostMsg::ScreenReader { enabled: true });
        // The state is required: a line without it must not read as "off" or "on".
        assert!(serde_json::from_str::<HostMsg>(r#"{"kind":"screen-reader"}"#).is_err());

        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut link = Link::new(Settings::new("true"));
        let log = seen.clone();
        link.accessibility_requests = Some(Box::new(move |r| log.lock().unwrap().push(r)));
        link.handle_line(r#"{"kind":"screen-reader","enabled":true}"#);
        link.handle_line(r#"{"kind":"accessibility-bus"}"#);
        link.handle_line(r#"{"kind":"screen-reader","enabled":false}"#);
        assert_eq!(
            *seen.lock().unwrap(),
            [
                AccessibilityRequest::ScreenReader(true),
                AccessibilityRequest::Address,
                AccessibilityRequest::ScreenReader(false),
            ]
        );
    }

    #[test]
    fn unknown_kinds_do_not_parse_as_appearance() {
        assert!(serde_json::from_str::<HostMsg>(r#"{"kind":"from-the-future"}"#).is_err());
        assert!(serde_json::from_str::<HostMsg>("not json").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn settings_write_only_changes_and_give_up_on_missing_keys() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("calls");
        let fake = dir.path().join("gsettings");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\necho \"$*\" >> {}\ncase \"$3\" in accent-color) echo 'No such key “accent-color”' >&2; exit 1;; esac\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut s = Settings::new(fake.to_str().unwrap());
        let want = settings_for(&Appearance {
            dark: Some(true),
            accent: Some("#3584e4".into()),
            ..Default::default()
        });
        assert_eq!(s.apply(&want), 1);
        assert_eq!(s.apply(&want), 0);
        let calls = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            calls.lines().collect::<Vec<_>>(),
            vec![
                "set org.gnome.desktop.interface color-scheme 'prefer-dark'",
                "set org.gnome.desktop.interface accent-color 'blue'",
            ]
        );
    }
}
