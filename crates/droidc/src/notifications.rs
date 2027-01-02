//! The guest's notifications, mirrored to Android over `droidc host-link`.
//!
//! GNOME Shell owns both notification services on the session bus, and an app reaches it one of two
//! ways: libnotify and friends call `org.freedesktop.Notifications.Notify`, while GApplication's
//! `GNotification` (and the portal, for Flatpaks) calls `org.gtk.Notifications.AddNotification`.
//! droidc can't replace the shell's server, so it watches the bus as a monitor
//! (`org.freedesktop.DBus.Monitoring.BecomeMonitor`) and reads those calls as they go by: each one
//! becomes a `notify` line for the host, and each withdrawal (`CloseNotification`,
//! `NotificationClosed`, `RemoveNotification`) a `close-notification` line.
//!
//! Going the other way, the host reports taps and dismissals on Android:
//!
//! - **An action** (`notification-action`) on a `GNotification` is run the way the shell would run
//!   it: `org.freedesktop.Application.ActivateAction` on the app's bus name for an `app.` action,
//!   `Activate` otherwise. Text typed into a reply is appended to the action's parameters, as the
//!   notification portal does. `org.freedesktop.Notifications` actions can't be run: only the server
//!   may emit `ActionInvoked`, so those notifications carry no actions and a tap only opens the
//!   desktop.
//! - **A dismissal** (`notification-closed`) withdraws the notification from the shell too.
//!
//! An app that asks the notification portal is droidc's own to answer
//! ([`xdg_desktop_portal_droidc::notification`]): it comes as [`from_portal`] instead, and what droidc
//! passes on to the shell for it is left out here. Its buttons all work.
//!
//! What a `notify` line carries beyond the text (all optional, so older hosts skip them):
//!
//! - **progress** (`value` hint), **ongoing** (`resident`), **timeout_ms** (`expire_timeout`),
//!   **transient**, **silent** (`suppress-sound`, the portal's `sound` of `silent`), **reply_placeholder**,
//!   **show_as_new**, and **body_markup** (`markup-body`, or a body that has markup in it);
//! - **stack tags** (`x-dunst-stack-tag`, `x-canonical-private-synchronous`) make the key
//!   `tag:<app>/<tag>`, so a script that never keeps the id still updates one notification;
//! - the portal's `display-hint` gives `lock_screen`, `transient` and `show_as_new`.
//!
//! Known gaps: a notification the user closes in GNOME's own list sends nothing on the bus for
//! `GNotification`s, so it stays on Android until the app withdraws it or the user dismisses it there;
//! notifications already showing when the link starts aren't seen; images sent as bytes are dropped, and
//! `number`, `job` and the `console` origin have no source yet.

use crate::notification_settings::LockScreen;
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use zbus::message::Type as MsgType;
use zbus::zvariant::{OwnedValue, Value};

const FDO: &str = "org.freedesktop.Notifications";
const FDO_PATH: &str = "/org/freedesktop/Notifications";
const GTK: &str = "org.gtk.Notifications";
const GTK_PATH: &str = "/org/gtk/Notifications";
const APP: &str = "org.freedesktop.Application";
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// The `ready` line's `capabilities` for notifications: the `notify` fields and `notification-closed`
/// reasons this build understands, so the host knows what to expect from an older guest droidc.
pub const CAPABILITIES: &[&str] = &[
    "notify-progress",
    "notify-tags",
    "notify-timeout",
    "notify-closed-reason",
    // Not a notification field: `open-uri` also carries `android-app://<package>` links.
    "open-android-app",
    // Nor this: saved passwords are kept by the host (see [`crate::secrets`]).
    "secrets",
];
/// Notify calls waiting for their reply (which carries the id). Replies come within milliseconds,
/// so a short queue is plenty; the oldest is dropped if a reply never comes.
const PENDING_MAX: usize = 64;

/// A notification as the host shows it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Notification {
    /// Stable across updates of the same notification: `fdo:<id>`, `gtk:<app id>/<id>`,
    /// `portal:<app id>/<id>`, or
    /// `tag:<app>/<stack tag>` when the sender set one.
    pub key: String,
    /// Which side produced it.
    pub origin: Origin,
    /// The app's ID (its desktop file name without `.desktop`), when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    /// The name the app gave itself (`org.freedesktop.Notifications` only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    pub title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<Icon>,
    /// `low`, `normal`, `high` or `urgent`.
    pub priority: &'static str,
    /// The sender's category (`im.received`, `email.arrived`, …), when it gives one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Buttons the host can offer, in order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<Action>,
    /// A progress bar, when the sender reports one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<Progress>,
    /// Stays until withdrawn: the sender asked for `resident`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ongoing: bool,
    /// Unix ms of the key's first progress, for a chronometer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
    /// The sender's `expire_timeout`, when it is positive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u32>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub transient: bool,
    /// No sound: the sender asked, or the guest's settings say so.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub silent: bool,
    /// How much the lock screen may show: the most private of the guest's settings and the portal's
    /// `display-hint`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock_screen: Option<LockScreen>,
    /// Alert again on this update (the portal's `show-as-new`).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub show_as_new: bool,
    /// The body has markup in it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub body_markup: bool,
    /// A picture: `image-path`, or the bytes of `image-data` or an icon, written to a file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<Image>,
    /// A badge count (LauncherEntry). Nothing sets it yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub number: Option<u32>,
    /// What an inline reply's text box says (`x-kde-reply-placeholder-text`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_placeholder: Option<String>,
    /// A long-running task rather than a message. Nothing sets it yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job: Option<Job>,
}

impl Notification {
    /// A bare notification: a desktop one with just a key and a title.
    pub fn new(key: impl Into<String>, title: impl Into<String>) -> Self {
        Notification {
            key: key.into(),
            origin: Origin::Desktop,
            app_id: None,
            app_name: None,
            title: title.into(),
            body: String::new(),
            icon: None,
            priority: "normal",
            category: None,
            actions: Vec::new(),
            progress: None,
            ongoing: false,
            started_at: None,
            timeout_ms: None,
            transient: false,
            silent: false,
            lock_screen: None,
            show_as_new: false,
            body_markup: false,
            image: None,
            number: None,
            reply_placeholder: None,
            job: None,
        }
    }
}

/// Where a notification came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    Desktop,
    Console,
}

/// A progress bar: a percentage, or `null` when unknown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Progress {
    pub value: Option<u8>,
    pub state: ProgressState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProgressState {
    Normal,
    Error,
    Paused,
}

/// A picture in a file in the guest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Image {
    pub path: String,
}

/// What kind of long-running task a notification stands for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Job {
    /// `app`, `unit` or `bootc`.
    pub source: &'static str,
    pub user_initiated: bool,
}

/// An icon in the guest: theme names to look up, or a file.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Icon {
    /// Icon theme names, best first.
    Names(Vec<String>),
    /// An absolute path in the guest.
    Path(String),
}

/// One button.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Action {
    /// What the host sends back in `notification-action`.
    pub id: String,
    pub label: String,
    /// The button takes typed text (the portal's `im.reply-with-text` purpose).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub reply: bool,
}

/// What a `notification-action` or `notification-closed` acts on.
#[derive(Debug, Clone, PartialEq)]
enum Source {
    Fdo(u32),
    Gtk {
        app_id: String,
        id: String,
        default: Option<GAction>,
        buttons: Vec<GAction>,
    },
}

/// A `GNotification` action: its detailed name and target.
#[derive(Debug, Clone, PartialEq)]
struct GAction {
    name: String,
    target: Option<OwnedValue>,
}

/// A change the host should hear about.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    Show(Box<Notification>),
    Close(String),
}

fn as_str(v: &Value) -> Option<String> {
    match v {
        Value::Str(s) => Some(s.to_string()),
        Value::ObjectPath(p) => Some(p.to_string()),
        Value::Value(v) => as_str(v),
        _ => None,
    }
}

fn as_u8(v: &Value) -> Option<u8> {
    match v {
        Value::U8(n) => Some(*n),
        Value::U32(n) => u8::try_from(*n).ok(),
        Value::I32(n) => u8::try_from(*n).ok(),
        Value::Value(v) => as_u8(v),
        _ => None,
    }
}

fn as_bool(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Value(v) => as_bool(v),
        _ => None,
    }
}

fn as_i64(v: &Value) -> Option<i64> {
    match v {
        Value::U8(n) => Some(i64::from(*n)),
        Value::I16(n) => Some(i64::from(*n)),
        Value::U16(n) => Some(i64::from(*n)),
        Value::I32(n) => Some(i64::from(*n)),
        Value::U32(n) => Some(i64::from(*n)),
        Value::I64(n) => Some(*n),
        Value::U64(n) => i64::try_from(*n).ok(),
        Value::Value(v) => as_i64(v),
        _ => None,
    }
}

fn unwrap<'a>(v: &'a Value<'a>) -> &'a Value<'a> {
    match v {
        Value::Value(inner) => unwrap(inner),
        v => v,
    }
}

/// An `app_icon` or image hint: a path or `file://` URI, else an icon name.
fn icon_from_str(s: &str) -> Option<Icon> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(p) = s.strip_prefix("file://") {
        return Some(Icon::Path(p.to_string()));
    }
    if s.starts_with('/') {
        return Some(Icon::Path(s.to_string()));
    }
    Some(Icon::Names(vec![s.to_string()]))
}

/// A serialized `GIcon`: `('themed', <['a', 'b']>)` or `('file', <'file:///…'>)`. Bytes are dropped.
fn icon_from_gicon(v: &Value) -> Option<Icon> {
    match unwrap(v) {
        Value::Structure(s) => {
            let f = s.fields();
            let kind = as_str(f.first()?)?;
            let data = unwrap(f.get(1)?);
            match kind.as_str() {
                "themed" => match data {
                    Value::Array(a) => {
                        let names: Vec<String> = a.iter().filter_map(as_str).collect();
                        (!names.is_empty()).then_some(Icon::Names(names))
                    }
                    v => as_str(v).map(|n| Icon::Names(vec![n])),
                },
                "file" => as_str(data).and_then(|u| icon_from_str(&u)),
                _ => None,
            }
        }
        // A plain string is GIcon's other serialized form.
        v => as_str(v).and_then(|s| icon_from_str(&s)),
    }
}

/// `org.freedesktop.Notifications.Notify`'s arguments, once the reply gave the id.
pub type FdoNotify = (
    String,
    u32,
    String,
    String,
    String,
    Vec<String>,
    HashMap<String, OwnedValue>,
    i32,
);

/// A notification from `Notify`. Its actions are left out: only the server can invoke them.
pub fn from_fdo(id: u32, call: &FdoNotify) -> Notification {
    let (app_name, _replaces, app_icon, summary, body, _actions, hints, timeout) = call;
    let hint = |k: &str| hints.get(k).map(|v| &**v);
    let priority = match hint("urgency").and_then(as_u8) {
        Some(0) => "low",
        Some(2) => "urgent",
        _ => "normal",
    };
    let image_path = ["image-path", "image_path"]
        .iter()
        .find_map(|k| hint(k).and_then(as_str))
        .and_then(|s| icon_from_str(&s));
    let image = match &image_path {
        Some(Icon::Path(p)) => Some(Image { path: p.clone() }),
        _ => None,
    };
    let icon = image_path.or_else(|| icon_from_str(app_icon));
    let flag = |k: &str| hint(k).and_then(as_bool).unwrap_or(false);
    let app_id = hint("desktop-entry")
        .and_then(as_str)
        .map(|s| s.trim_end_matches(".desktop").to_string())
        .filter(|s| !s.is_empty());
    let app_name = Some(app_name.clone()).filter(|s| !s.is_empty());
    // A sender that keeps a tag, not the id, still updates one notification.
    let tag = ["x-dunst-stack-tag", "x-canonical-private-synchronous"]
        .iter()
        .find_map(|k| hint(k).and_then(as_str).filter(|t| !t.is_empty()));
    let key = match tag {
        Some(t) => format!(
            "tag:{}/{t}",
            app_id
                .as_deref()
                .or(app_name.as_deref())
                .unwrap_or_default()
        ),
        None => format!("fdo:{id}"),
    };
    let progress = hint("value")
        .and_then(as_i64)
        .filter(|v| *v >= 0)
        .and_then(|v| u8::try_from(v.min(100)).ok())
        .map(|v| Progress {
            value: Some(v),
            state: ProgressState::Normal,
        });
    Notification {
        app_id,
        app_name,
        body: body.clone(),
        icon,
        priority,
        category: hint("category").and_then(as_str).filter(|s| !s.is_empty()),
        progress,
        ongoing: flag("resident"),
        timeout_ms: u32::try_from(*timeout).ok().filter(|t| *t > 0),
        transient: flag("transient"),
        silent: flag("suppress-sound"),
        // GNOME Shell reads markup in every body.
        body_markup: body.contains(['<', '&']),
        image,
        reply_placeholder: hint("x-kde-reply-placeholder-text")
            .and_then(as_str)
            .filter(|s| !s.is_empty()),
        ..Notification::new(key, summary.clone())
    }
}

fn gaction(name: Option<String>, target: Option<&Value>) -> Option<GAction> {
    let name = name.filter(|n| !n.is_empty())?;
    Some(GAction {
        name,
        target: target.and_then(|t| unwrap(t).try_to_owned().ok()),
    })
}

/// The portal's `display-hint`: an array of strings (a lone string is read too).
fn display_hints(v: Option<&Value>) -> Vec<String> {
    match v.map(unwrap) {
        Some(Value::Array(a)) => a.iter().filter_map(as_str).collect(),
        Some(v) => as_str(v).into_iter().collect(),
        None => Vec::new(),
    }
}

/// A notification from `AddNotification`, with what's needed to run its actions later.
fn from_gtk(app_id: &str, id: &str, n: &HashMap<String, OwnedValue>) -> (Notification, Source) {
    let get = |k: &str| n.get(k).map(|v| &**v);
    let priority = match get("priority").and_then(as_str).as_deref() {
        Some("low") => "low",
        Some("high") => "high",
        Some("urgent") => "urgent",
        _ => "normal",
    };
    let default = gaction(
        get("default-action").and_then(as_str),
        get("default-action-target"),
    );
    let mut buttons = Vec::new();
    let mut actions = Vec::new();
    if let Some(Value::Array(list)) = get("buttons").map(unwrap) {
        for b in list.iter() {
            let Value::Dict(d) = unwrap(b) else { continue };
            let field = |k: &str| {
                d.iter()
                    .find(|(name, _)| as_str(name).as_deref() == Some(k))
                    .map(|(_, v)| unwrap(v))
            };
            let label = field("label").and_then(as_str);
            let action = gaction(field("action").and_then(as_str), field("target"));
            let (Some(label), Some(action)) = (label, action) else {
                continue;
            };
            let purpose = field("purpose").and_then(as_str);
            actions.push(Action {
                id: buttons.len().to_string(),
                label,
                reply: purpose.as_deref() == Some("im.reply-with-text"),
            });
            buttons.push(action);
        }
    }
    let hints = display_hints(get("display-hint"));
    let has = |h: &str| hints.iter().any(|x| x == h);
    let portal_lock = if has("hide-on-lock-screen") {
        Some(LockScreen::Hide)
    } else if has("hide-content-on-lock-screen") {
        Some(LockScreen::HideContent)
    } else {
        None
    };
    // The portal's `markup-body` replaces `body` when both are there.
    let markup = get("markup-body")
        .and_then(as_str)
        .filter(|s| !s.is_empty());
    let body_markup = markup.is_some();
    let silent = get("sound").and_then(as_str).as_deref() == Some("silent");
    let note = Notification {
        app_id: Some(app_id.to_string()).filter(|s| !s.is_empty()),
        body: markup.unwrap_or_else(|| get("body").and_then(as_str).unwrap_or_default()),
        icon: get("icon").and_then(icon_from_gicon),
        priority,
        category: get("category").and_then(as_str).filter(|s| !s.is_empty()),
        actions,
        transient: has("transient"),
        silent,
        lock_screen: portal_lock,
        show_as_new: has("show-as-new"),
        body_markup,
        ..Notification::new(
            format!("gtk:{app_id}/{id}"),
            get("title").and_then(as_str).unwrap_or_default(),
        )
    };
    let src = Source::Gtk {
        app_id: app_id.to_string(),
        id: id.to_string(),
        default,
        buttons,
    };
    (note, src)
}

/// A notification an app gave the portal.
pub fn from_portal(n: &xdg_desktop_portal_droidc::notification::Notification) -> Notification {
    let (mut note, _) = from_gtk(&n.app_id, &n.id, &n.content);
    note.key = portal_key(&n.app_id, &n.id);
    note
}

/// The key of a notification an app gave the portal.
pub fn portal_key(app_id: &str, id: &str) -> String {
    format!("portal:{app_id}/{id}")
}

/// The app and ID in such a key, `None` for the others.
pub fn portal_of(key: &str) -> Option<(&str, &str)> {
    key.strip_prefix("portal:")?.split_once('/')
}

/// The object path GApplication exports for an app ID: `org.gnome.Foo-Bar` is
/// `/org/gnome/Foo_Bar`.
pub fn app_path(app_id: &str) -> String {
    let mut p = String::with_capacity(app_id.len() + 1);
    p.push('/');
    for c in app_id.chars() {
        p.push(match c {
            '.' => '/',
            '-' => '_',
            c => c,
        });
    }
    p
}

/// Reads the bus traffic a monitor sees and turns it into changes for the host.
struct Tracker {
    /// `(caller, serial)` of `Notify` calls awaiting their reply.
    pending: VecDeque<((String, u32), FdoNotify)>,
    shown: HashMap<String, Source>,
    /// The key each `org.freedesktop.Notifications` id stands for now, so a tagged notification's
    /// older ids don't take down its newest one when they go.
    ids: HashMap<u32, String>,
    /// When each key with progress was first seen, Unix ms.
    started: HashMap<String, u64>,
    now_ms: fn() -> u64,
    /// The bus name of droidc's portal backend, which tells the host itself.
    portal: Option<String>,
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

impl Default for Tracker {
    fn default() -> Self {
        Tracker::new(None)
    }
}

impl Tracker {
    fn new(portal: Option<String>) -> Self {
        Tracker {
            pending: VecDeque::new(),
            shown: HashMap::new(),
            ids: HashMap::new(),
            started: HashMap::new(),
            now_ms: unix_ms,
            portal,
        }
    }

    fn on_message(&mut self, msg: &zbus::Message) -> Option<Change> {
        let h = msg.header();
        match h.message_type() {
            MsgType::MethodCall => {
                let iface = h.interface()?.to_string();
                let member = h.member()?.to_string();
                let sender = h.sender().map(|s| s.to_string()).unwrap_or_default();
                if self.portal.as_deref() == Some(&sender) {
                    return None;
                }
                match (iface.as_str(), member.as_str()) {
                    (FDO, "Notify") => {
                        let call: FdoNotify = msg.body().deserialize().ok()?;
                        if self.pending.len() >= PENDING_MAX {
                            self.pending.pop_front();
                        }
                        let serial = h.primary().serial_num().get();
                        self.pending.push_back(((sender, serial), call));
                        None
                    }
                    (FDO, "CloseNotification") => {
                        let (id,): (u32,) = msg.body().deserialize().ok()?;
                        self.close_fdo(id)
                    }
                    (GTK, "AddNotification") => {
                        let (app_id, id, n): (String, String, HashMap<String, OwnedValue>) =
                            msg.body().deserialize().ok()?;
                        let (note, src) = from_gtk(&app_id, &id, &n);
                        self.show(note, src)
                    }
                    (GTK, "RemoveNotification") => {
                        let (app_id, id): (String, String) = msg.body().deserialize().ok()?;
                        self.close(format!("gtk:{app_id}/{id}"))
                    }
                    _ => None,
                }
            }
            MsgType::MethodReturn => {
                if self.pending.is_empty() {
                    return None;
                }
                let to = h.destination()?.to_string();
                let serial = h.reply_serial()?.get();
                let at = self
                    .pending
                    .iter()
                    .position(|((c, s), _)| *s == serial && *c == to)?;
                let (_, call) = self.pending.remove(at)?;
                let (id,): (u32,) = msg.body().deserialize().ok()?;
                self.show(from_fdo(id, &call), Source::Fdo(id))
            }
            MsgType::Signal => {
                if h.interface()?.as_str() != FDO || h.member()?.as_str() != "NotificationClosed" {
                    return None;
                }
                let (id, _reason): (u32, u32) = msg.body().deserialize().ok()?;
                self.close_fdo(id)
            }
            _ => None,
        }
    }

    /// Records the notification, with when it started and which id it stands for.
    fn show(&mut self, mut note: Notification, src: Source) -> Option<Change> {
        if note.progress.is_some() {
            let now = (self.now_ms)();
            note.started_at = Some(*self.started.entry(note.key.clone()).or_insert(now));
        } else {
            self.started.remove(&note.key);
        }
        if let Source::Fdo(id) = src {
            if let Some(Source::Fdo(old)) = self.shown.get(&note.key) {
                if *old != id {
                    self.ids.remove(old);
                }
            }
            self.ids.insert(id, note.key.clone());
        }
        self.shown.insert(note.key.clone(), src);
        Some(Change::Show(Box::new(note)))
    }

    /// Takes a key out of the books. The source it had, if it was shown.
    fn forget(&mut self, key: &str) -> Option<Source> {
        self.started.remove(key);
        self.ids.retain(|_, k| k != key);
        self.shown.remove(key)
    }

    /// Forgets a notification; only one the host was told about is worth a line.
    fn close(&mut self, key: String) -> Option<Change> {
        self.forget(&key).map(|_| Change::Close(key))
    }

    /// An `org.freedesktop.Notifications` id went away. Only the id a key stands for now closes it.
    fn close_fdo(&mut self, id: u32) -> Option<Change> {
        let key = self.ids.remove(&id)?;
        match self.shown.get(&key) {
            Some(Source::Fdo(current)) if *current == id => self.close(key),
            _ => None,
        }
    }
}

/// What the host's lines act on: shared between the bus thread and the link.
pub struct Mirror {
    tracker: Mutex<Tracker>,
    conn: OnceLock<zbus::blocking::Connection>,
}

impl Mirror {
    fn new(portal: Option<String>) -> Self {
        Mirror {
            tracker: Mutex::new(Tracker::new(portal)),
            conn: OnceLock::new(),
        }
    }

    fn source(&self, key: &str) -> Option<Source> {
        self.tracker.lock().ok()?.shown.get(key).cloned()
    }

    fn conn(&self) -> Result<&zbus::blocking::Connection, String> {
        self.conn
            .get()
            .ok_or_else(|| "not connected to the session bus".to_string())
    }

    /// Runs a button (`action` is its id) or, with none, the notification's default action.
    pub fn activate(
        &self,
        key: &str,
        action: Option<&str>,
        text: Option<&str>,
    ) -> Result<(), String> {
        let src = self
            .source(key)
            .ok_or_else(|| format!("{key}: no such notification"))?;
        let Source::Gtk {
            app_id,
            default,
            buttons,
            ..
        } = src
        else {
            // Only the shell can invoke these; the host opening the desktop is all there is.
            return Ok(());
        };
        let chosen = match action {
            Some(a) => Some(
                a.parse::<usize>()
                    .ok()
                    .and_then(|i| buttons.get(i).cloned())
                    .ok_or_else(|| format!("{key}: no action {a}"))?,
            ),
            None => default,
        };
        let conn = self.conn()?;
        let path = app_path(&app_id);
        let platform: HashMap<&str, Value> = HashMap::new();
        let res = match chosen
            .as_ref()
            .and_then(|a| a.name.strip_prefix("app.").map(|n| (n, a)))
        {
            Some((name, a)) => {
                let mut params: Vec<Value> = Vec::new();
                if let Some(t) = &a.target {
                    params.push(Value::from(t.try_clone().map_err(|e| e.to_string())?));
                }
                if let Some(t) = text {
                    params.push(Value::from(t));
                }
                conn.call_method(
                    Some(app_id.as_str()),
                    path.as_str(),
                    Some(APP),
                    "ActivateAction",
                    &(name, params, platform),
                )
            }
            // No action, or one outside the app's group: bring the app up, as the shell does.
            None => conn.call_method(
                Some(app_id.as_str()),
                path.as_str(),
                Some(APP),
                "Activate",
                &(platform,),
            ),
        };
        res.map(|_| ()).map_err(|e| format!("{app_id}: {e}"))
    }

    /// Android took it down. `reason` is the host's: `dismissed` (the user swiped it, also when
    /// absent) withdraws it from the shell too; `expired` (Android's timeout) and `app` (the host
    /// answering our own `close-notification`) only forget it, since the shell has its own timeout
    /// and the app already withdrew the latter.
    pub fn dismiss(&self, key: &str, reason: Option<&str>) -> Result<(), String> {
        let src = {
            let mut t = self.tracker.lock().map_err(|e| e.to_string())?;
            t.forget(key)
        };
        let Some(src) = src else { return Ok(()) };
        if matches!(reason, Some("expired" | "app")) {
            return Ok(());
        }
        let conn = self.conn()?;
        match src {
            Source::Fdo(id) => {
                conn.call_method(Some(FDO), FDO_PATH, Some(FDO), "CloseNotification", &(id,))
            }
            Source::Gtk { app_id, id, .. } => conn.call_method(
                Some(GTK),
                GTK_PATH,
                Some(GTK),
                "RemoveNotification",
                &(app_id.as_str(), id.as_str()),
            ),
        }
        .map(|_| ())
        .map_err(|e| e.to_string())
    }
}

fn session(timeout: Option<Duration>) -> zbus::Result<zbus::blocking::Connection> {
    let b = zbus::blocking::connection::Builder::session()?;
    match timeout {
        Some(t) => b.method_timeout(t).build(),
        None => b.build(),
    }
}

/// Connects, retrying until the session bus is up (the link may start before it).
fn connect() -> zbus::blocking::Connection {
    let mut said = false;
    loop {
        match session(Some(CALL_TIMEOUT)) {
            Ok(c) => return c,
            Err(e) => {
                if !said {
                    eprintln!("host-link: notifications: waiting for the session bus: {e}");
                    said = true;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

const RULES: [&str; 6] = [
    "type='method_call',interface='org.freedesktop.Notifications',member='Notify'",
    "type='method_call',interface='org.freedesktop.Notifications',member='CloseNotification'",
    "type='signal',interface='org.freedesktop.Notifications',member='NotificationClosed'",
    "type='method_call',interface='org.gtk.Notifications',member='AddNotification'",
    "type='method_call',interface='org.gtk.Notifications',member='RemoveNotification'",
    // Notify's reply carries the id. Monitors can't match on reply serials, so every reply is seen
    // and all but the awaited ones are dropped at once.
    "type='method_return'",
];

fn watch(mirror: &Mirror, out: &Arc<Mutex<dyn Write + Send>>) -> Result<(), String> {
    let conn = connect();
    let _ = mirror.conn.set(conn);
    // A monitor connection can't send anything after this call, so it is a second one.
    let mon = session(None).map_err(|e| e.to_string())?;
    let rules: Vec<&str> = RULES.to_vec();
    mon.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus.Monitoring"),
        "BecomeMonitor",
        &(rules, 0u32),
    )
    .map_err(|e| format!("can't watch the bus: {e}"))?;
    eprintln!("host-link: notifications: watching the session bus");
    for msg in zbus::blocking::MessageIterator::from(mon) {
        let Ok(msg) = msg else { break };
        let change = match mirror.tracker.lock() {
            Ok(mut t) => t.on_message(&msg),
            Err(_) => break,
        };
        let line = match change {
            Some(Change::Show(n)) => serde_json::to_string(&crate::host_link::GuestMsg::Notify(n)),
            Some(Change::Close(key)) => {
                serde_json::to_string(&crate::host_link::GuestMsg::CloseNotification { key })
            }
            None => continue,
        };
        let Ok(line) = line else { continue };
        let Ok(mut o) = out.lock() else { break };
        if writeln!(o, "{line}").and_then(|()| o.flush()).is_err() {
            break;
        }
    }
    Err("the session bus went away".into())
}

/// Starts mirroring in the background. Lines go to `out`, which the link shares. `portal` is the bus name
/// of droidc's portal backend, whose notifications the host has already.
pub fn start(out: Arc<Mutex<dyn Write + Send>>, portal: Option<String>) -> Arc<Mirror> {
    let mirror = Arc::new(Mirror::new(portal));
    let m = mirror.clone();
    std::thread::spawn(move || {
        if let Err(e) = watch(&m, &out) {
            eprintln!("host-link: notifications: {e}");
        }
    });
    mirror
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ov(v: impl Into<Value<'static>>) -> OwnedValue {
        v.into().try_to_owned().unwrap()
    }

    #[test]
    fn app_paths_follow_gapplication() {
        assert_eq!(app_path("org.gnome.Fractal"), "/org/gnome/Fractal");
        assert_eq!(app_path("io.github.foo-bar.App"), "/io/github/foo_bar/App");
    }

    #[test]
    fn libnotify_calls_become_notifications() {
        let mut hints = HashMap::new();
        hints.insert("urgency".to_string(), ov(2u8));
        hints.insert("desktop-entry".to_string(), ov("org.gnome.Evolution"));
        hints.insert("category".to_string(), ov("email.arrived"));
        let call: FdoNotify = (
            "Evolution".into(),
            0,
            "mail-unread".into(),
            "New mail".into(),
            "From Ada".into(),
            vec!["default".into(), "Open".into()],
            hints,
            -1,
        );
        let n = from_fdo(12, &call);
        assert_eq!(n.key, "fdo:12");
        assert_eq!(n.app_id.as_deref(), Some("org.gnome.Evolution"));
        assert_eq!(n.app_name.as_deref(), Some("Evolution"));
        assert_eq!(n.priority, "urgent");
        assert_eq!(n.icon, Some(Icon::Names(vec!["mail-unread".into()])));
        assert_eq!(n.category.as_deref(), Some("email.arrived"));
        assert!(n.actions.is_empty());

        let mut hints = HashMap::new();
        hints.insert("image-path".to_string(), ov("file:///tmp/a.png"));
        let call: FdoNotify = (
            String::new(),
            0,
            String::new(),
            "T".into(),
            String::new(),
            vec![],
            hints,
            -1,
        );
        let n = from_fdo(1, &call);
        assert_eq!(n.icon, Some(Icon::Path("/tmp/a.png".into())));
        assert_eq!(n.app_name, None);
        assert_eq!(
            serde_json::to_value(&n).unwrap(),
            serde_json::json!({"key":"fdo:1","origin":"desktop","title":"T","icon":{"path":"/tmp/a.png"},"priority":"normal","image":{"path":"/tmp/a.png"}})
        );
    }

    #[test]
    fn a_portal_notification_has_a_key_of_its_own() {
        let n = xdg_desktop_portal_droidc::notification::Notification {
            app_id: "org.example.App".into(),
            id: "chat/1".into(),
            content: HashMap::from([("title".to_string(), ov("Ada"))]),
        };
        let note = from_portal(&n);
        assert_eq!(note.title, "Ada");
        assert_eq!(note.app_id.as_deref(), Some("org.example.App"));
        assert_eq!(portal_of(&note.key), Some(("org.example.App", "chat/1")));
        assert_eq!(portal_of(&portal_key("", "1")), Some(("", "1")));
        assert_eq!(portal_of("gtk:org.example.App/1"), None);
    }

    #[test]
    fn what_the_portal_passes_on_is_not_mirrored_again() {
        let call = |sender: &'static str| {
            zbus::Message::method_call(GTK_PATH, "AddNotification")
                .unwrap()
                .sender(sender)
                .unwrap()
                .interface(GTK)
                .unwrap()
                .build(&("a.b", "1", HashMap::from([("title", Value::from("T"))])))
                .unwrap()
        };
        let mut t = Tracker::new(Some(":1.7".into()));
        assert!(t.on_message(&call(":1.7")).is_none());
        assert!(t.on_message(&call(":1.8")).is_some());
    }

    #[test]
    fn gnotifications_keep_their_actions() {
        let mut button = HashMap::new();
        button.insert("label", Value::from("Reply"));
        button.insert("action", Value::from("app.reply"));
        button.insert("target", Value::from("room-1"));
        button.insert("purpose", Value::from("im.reply-with-text"));
        let mut bad = HashMap::new();
        bad.insert("label", Value::from("No action"));
        let mut n = HashMap::new();
        n.insert("title".to_string(), ov("Ada"));
        n.insert("body".to_string(), ov("Lunch?"));
        n.insert("priority".to_string(), ov("high"));
        n.insert(
            "icon".to_string(),
            ov(Value::from((
                "themed",
                Value::from(vec!["avatar-default", "user"]),
            ))),
        );
        n.insert("default-action".to_string(), ov("app.open-room"));
        n.insert(
            "default-action-target".to_string(),
            ov(Value::from("room-1")),
        );
        n.insert("buttons".to_string(), ov(vec![button, bad]));
        let (note, src) = from_gtk("org.gnome.Fractal", "m1", &n);
        assert_eq!(note.key, "gtk:org.gnome.Fractal/m1");
        assert_eq!(note.title, "Ada");
        assert_eq!(note.priority, "high");
        assert_eq!(
            note.icon,
            Some(Icon::Names(vec!["avatar-default".into(), "user".into()]))
        );
        assert_eq!(
            note.actions,
            vec![Action {
                id: "0".into(),
                label: "Reply".into(),
                reply: true
            }]
        );
        let Source::Gtk {
            default, buttons, ..
        } = src
        else {
            panic!("not a GNotification");
        };
        assert_eq!(default.unwrap().name, "app.open-room");
        assert_eq!(buttons.len(), 1);
        assert_eq!(
            buttons[0].target.as_ref().and_then(|t| as_str(t)),
            Some("room-1".into())
        );
    }

    fn call(hints: &[(&str, OwnedValue)], timeout: i32) -> FdoNotify {
        (
            "App".into(),
            0,
            String::new(),
            "Title".into(),
            "Body".into(),
            vec![],
            hints
                .iter()
                .map(|(k, v)| ((*k).to_string(), v.try_clone().unwrap()))
                .collect(),
            timeout,
        )
    }

    #[test]
    fn hints_become_fields() {
        let n = from_fdo(
            3,
            &call(
                &[
                    ("value", ov(42i32)),
                    ("resident", ov(true)),
                    ("transient", ov(true)),
                    ("suppress-sound", ov(true)),
                    ("x-kde-reply-placeholder-text", ov("Reply to Ada")),
                ],
                5000,
            ),
        );
        assert_eq!(n.key, "fdo:3");
        assert_eq!(
            n.progress,
            Some(Progress {
                value: Some(42),
                state: ProgressState::Normal
            })
        );
        assert!(n.ongoing && n.transient && n.silent);
        assert_eq!(n.timeout_ms, Some(5000));
        assert_eq!(n.reply_placeholder.as_deref(), Some("Reply to Ada"));
        assert!(!n.show_as_new && !n.body_markup);
        assert_eq!(n.origin, Origin::Desktop);
        let json = serde_json::to_value(&n).unwrap();
        assert_eq!(
            json["progress"],
            serde_json::json!({"value": 42, "state": "normal"})
        );
        assert_eq!(json["timeout_ms"], 5000);
        assert_eq!(json["origin"], "desktop");

        // Nothing set: none of it is on the line.
        let n = from_fdo(4, &call(&[], -1));
        let json = serde_json::to_value(&n).unwrap();
        for k in [
            "progress",
            "ongoing",
            "timeout_ms",
            "transient",
            "silent",
            "lock_screen",
            "show_as_new",
            "body_markup",
            "image",
            "number",
            "reply_placeholder",
            "job",
            "started_at",
        ] {
            assert!(json.get(k).is_none(), "{k}");
        }
        assert_eq!(from_fdo(4, &call(&[], 0)).timeout_ms, None);
        assert_eq!(from_fdo(4, &call(&[], 1)).timeout_ms, Some(1));
        // A hint of the wrong type is ignored.
        let n = from_fdo(
            4,
            &call(&[("resident", ov("yes")), ("value", ov("half"))], -1),
        );
        assert!(!n.ongoing && n.progress.is_none());
    }

    #[test]
    fn progress_is_clamped_and_negative_means_none() {
        let v = |x: i32| {
            from_fdo(1, &call(&[("value", ov(x))], -1))
                .progress
                .map(|p| p.value)
        };
        assert_eq!(v(0), Some(Some(0)));
        assert_eq!(v(100), Some(Some(100)));
        assert_eq!(v(101), Some(Some(100)));
        assert_eq!(v(i32::MAX), Some(Some(100)));
        assert_eq!(v(-1), None);
        // Other integer types, as some clients send.
        let n = from_fdo(1, &call(&[("value", ov(7u8))], -1));
        assert_eq!(n.progress.unwrap().value, Some(7));
    }

    #[test]
    fn markup_in_a_libnotify_body_is_flagged() {
        let with = |b: &str| {
            let mut c = call(&[], -1);
            c.4 = b.into();
            from_fdo(1, &c).body_markup
        };
        assert!(with("<b>bold</b>"));
        assert!(with("fish &amp; chips"));
        assert!(!with("plain"));
        assert!(!with(""));
    }

    #[test]
    fn stack_tags_make_the_key() {
        let n = from_fdo(
            9,
            &call(
                &[
                    ("x-dunst-stack-tag", ov("volume")),
                    ("desktop-entry", ov("org.example.Mixer.desktop")),
                ],
                -1,
            ),
        );
        assert_eq!(n.key, "tag:org.example.Mixer/volume");
        // Without a desktop entry the app's name stands in.
        let n = from_fdo(
            9,
            &call(&[("x-canonical-private-synchronous", ov("brightness"))], -1),
        );
        assert_eq!(n.key, "tag:App/brightness");
        // An empty tag is no tag.
        let n = from_fdo(9, &call(&[("x-dunst-stack-tag", ov(""))], -1));
        assert_eq!(n.key, "fdo:9");
        // The dunst tag wins when both are there.
        let n = from_fdo(
            9,
            &call(
                &[
                    ("x-canonical-private-synchronous", ov("b")),
                    ("x-dunst-stack-tag", ov("a")),
                ],
                -1,
            ),
        );
        assert_eq!(n.key, "tag:App/a");
    }

    #[test]
    fn portal_hints_become_fields() {
        let mut n = HashMap::new();
        n.insert("title".to_string(), ov("T"));
        n.insert("body".to_string(), ov("plain"));
        n.insert("markup-body".to_string(), ov("<b>rich</b>"));
        n.insert(
            "display-hint".to_string(),
            ov(vec![
                "transient",
                "show-as-new",
                "hide-content-on-lock-screen",
            ]),
        );
        n.insert("sound".to_string(), ov("silent"));
        let (note, _) = from_gtk("org.example.App", "1", &n);
        assert_eq!(note.body, "<b>rich</b>");
        assert!(note.body_markup && note.transient && note.show_as_new && note.silent);
        assert_eq!(note.lock_screen, Some(LockScreen::HideContent));

        n.insert(
            "display-hint".to_string(),
            ov(vec!["hide-on-lock-screen", "hide-content-on-lock-screen"]),
        );
        n.insert("sound".to_string(), ov("default"));
        n.remove("markup-body");
        let (note, _) = from_gtk("org.example.App", "1", &n);
        assert_eq!(note.lock_screen, Some(LockScreen::Hide));
        assert_eq!(note.body, "plain");
        assert!(!note.body_markup && !note.transient && !note.show_as_new && !note.silent);

        // A lone string hint is read too, and the sound can be a file (ignored).
        n.insert("display-hint".to_string(), ov("tray"));
        let (note, _) = from_gtk("org.example.App", "1", &n);
        assert_eq!(note.lock_screen, None);
        assert_eq!(display_hints(None), Vec::<String>::new());
    }

    fn fixed_clock() -> u64 {
        1_000
    }

    fn tracker() -> Tracker {
        let mut t = Tracker::new(None);
        t.now_ms = fixed_clock;
        t
    }

    fn shown(c: Option<Change>) -> Notification {
        match c {
            Some(Change::Show(n)) => *n,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn started_at_is_the_first_sighting_of_progress() {
        let mut t = tracker();
        let mut n = Notification::new("fdo:1", "T");
        n.progress = Some(Progress {
            value: Some(1),
            state: ProgressState::Normal,
        });
        let first = shown(t.show(n.clone(), Source::Fdo(1)));
        assert_eq!(first.started_at, Some(1_000));
        t.now_ms = || 9_000;
        let later = shown(t.show(n.clone(), Source::Fdo(1)));
        assert_eq!(later.started_at, Some(1_000));
        // No progress: none, and the clock starts over for the next run.
        n.progress = None;
        assert_eq!(shown(t.show(n.clone(), Source::Fdo(1))).started_at, None);
        n.progress = Some(Progress {
            value: None,
            state: ProgressState::Normal,
        });
        assert_eq!(shown(t.show(n, Source::Fdo(1))).started_at, Some(9_000));
    }

    #[test]
    fn a_tagged_key_follows_its_newest_id() {
        let mut t = tracker();
        let key = "tag:App/volume";
        shown(t.show(Notification::new(key, "1"), Source::Fdo(5)));
        shown(t.show(Notification::new(key, "2"), Source::Fdo(6)));
        // The old id going away (the shell replaced it) says nothing about the live one.
        assert_eq!(t.close_fdo(5), None);
        assert!(t.shown.contains_key(key));
        // The current id closes the key, and only once.
        assert_eq!(t.close_fdo(6), Some(Change::Close(key.into())));
        assert_eq!(t.close_fdo(6), None);
        assert!(t.shown.is_empty() && t.ids.is_empty());
        // Ids nobody knows are nothing.
        assert_eq!(t.close_fdo(77), None);
    }

    #[test]
    fn dismissing_forgets_a_key_and_its_ids() {
        let mut t = tracker();
        shown(t.show(Notification::new("fdo:3", "x"), Source::Fdo(3)));
        assert!(matches!(t.forget("fdo:3"), Some(Source::Fdo(3))));
        assert_eq!(t.close_fdo(3), None);
        assert!(t.forget("fdo:3").is_none());
    }

    #[test]
    fn an_image_path_from_the_sender_is_kept() {
        let mut t = tracker();
        let mut n = Notification::new("fdo:3", "x");
        n.image = Some(Image {
            path: "/tmp/p.png".into(),
        });
        let n = shown(t.show(n, Source::Fdo(3)));
        assert_eq!(n.image.unwrap().path, "/tmp/p.png");
    }
}
