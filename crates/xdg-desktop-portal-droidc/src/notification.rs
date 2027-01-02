//! The Notification portal: an app's notifications reach Android, and their buttons the app.
//!
//! An app gives the portal a notification; the host shows it on Android ([`Request::Notify`]), and the
//! backend gives it to the guest's own notification server (`org.freedesktop.Notifications`, a desktop's
//! shell) as well, so that it shows there as before. Whoever presses a button, on Android
//! ([`crate::Backend::notification_action`]) or in the guest, the app is told the way its portal says:
//! `ActivateAction` on the app itself for an action it exports (`app.…`), and otherwise the portal's
//! `ActionInvoked`. One that is dismissed on one side goes on the other.
//!
//! Pictures come as bytes or a file descriptor. They are written to [`DIR`] in the files directory, and
//! the notification names the file instead, for the host and the guest's server to read.

use crate::host::{Host, Request};
use crate::{error::Result, OBJECT_PATH};
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use zbus::blocking::{Connection, Proxy};
use zbus::message::Flags;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedFd, OwnedValue, Value};

pub const INTERFACE: &str = "org.freedesktop.impl.portal.Notification";
/// Where pictures are, in the files directory.
pub const DIR: &str = "notifications";
/// The interface version whose notifications say how private they are and take typed replies.
const VERSION: u32 = 2;
const MAX_PICTURE: u64 = 8 * 1024 * 1024;
/// What Android treats in a way of its own.
const CATEGORIES: [&str; 5] = [
    "im.received",
    "alarm.ringing",
    "call.incoming",
    "call.ongoing",
    "call.unanswered",
];
const PURPOSES: [&str; 3] = ["im.reply-with-text", "call.accept", "call.decline"];

const SERVER: &str = "org.freedesktop.Notifications";
const SERVER_PATH: &str = "/org/freedesktop/Notifications";
const APPLICATION: &str = "org.freedesktop.Application";
/// The server's word for a press on the notification itself.
const DEFAULT: &str = "default";
/// `NotificationClosed`'s reason for one that ran out of time.
const EXPIRED: u32 = 1;

/// An app's notification, by the app's ID and the ID the app gave it. One with the same two replaces it.
#[derive(Debug, Clone, PartialEq)]
pub struct Notification {
    pub app_id: String,
    pub id: String,
    /// As the portal describes them: `title`, `body`, `icon`, `priority`, `buttons` and so on. An icon
    /// is a themed one or a file.
    pub content: HashMap<String, OwnedValue>,
}

impl Notification {
    fn text(&self, key: &str) -> Option<&str> {
        self.content.get(key).and_then(|v| string(v))
    }

    fn hinted(&self, hint: &str) -> bool {
        let list = self.content.get("display-hint").map(|v| unwrap(v));
        matches!(list, Some(Value::Array(a)) if a.iter().any(|h| string(h) == Some(hint)))
    }

    /// What a press on the notification does.
    fn default_action(&self) -> Option<Action> {
        let target = self.content.get("default-action-target");
        Action::new(self.text("default-action"), target.map(|v| &**v))
    }

    /// The buttons, each with its label. The host names one by its place here.
    fn buttons(&self) -> Vec<(String, Action)> {
        let Some(Value::Array(list)) = self.content.get("buttons").map(|v| unwrap(v)) else {
            return Vec::new();
        };
        let button = |b: &Value<'_>| {
            let Value::Dict(d) = unwrap(b) else {
                return None;
            };
            let field = |key| d.iter().find(|(k, _)| string(k) == Some(key)).map(|f| f.1);
            let action = Action::new(field("action").and_then(string), field("target"))?;
            Some((field("label").and_then(string)?.to_string(), action))
        };
        list.iter().filter_map(button).collect()
    }
}

/// An app's action, and what it is called with.
#[derive(Debug, Clone, PartialEq)]
struct Action {
    name: String,
    target: Option<OwnedValue>,
}

impl Action {
    fn new(name: Option<&str>, target: Option<&Value<'_>>) -> Option<Action> {
        Some(Action {
            name: name.filter(|n| !n.is_empty())?.to_string(),
            target: target.and_then(|t| unwrap(t).try_to_owned().ok()),
        })
    }
}

fn unwrap<'a>(v: &'a Value<'a>) -> &'a Value<'a> {
    match v {
        Value::Value(inner) => unwrap(inner),
        v => v,
    }
}

fn string<'a>(v: &'a Value<'a>) -> Option<&'a str> {
    match unwrap(v) {
        Value::Str(s) => Some(s.as_str()),
        _ => None,
    }
}

/// The object path an app exports for its ID: `/org/gnome/Foo_Bar` for `org.gnome.Foo-Bar`.
fn app_path(app_id: &str) -> String {
    format!("/{}", app_id.replace('.', "/").replace('-', "_"))
}

/// Who a notification is from, and its ID.
type Key = (String, String);

/// Something for the guest's server, in the order the apps said it.
enum Job {
    Show(Arc<Notification>),
    Close(Key),
}

#[derive(Default)]
struct State {
    shown: HashMap<Key, Arc<Notification>>,
    /// The server's ids.
    ids: HashMap<u32, Key>,
    /// What lets an app take the focus, which the server says right before a press.
    token: Option<(u32, String)>,
}

pub(crate) struct Notifications {
    host: Arc<dyn Host>,
    dir: PathBuf,
    state: Mutex<State>,
    jobs: Sender<Job>,
    /// Taken by [`Self::start`].
    todo: Mutex<Option<Receiver<Job>>>,
}

impl Notifications {
    /// Pictures go to [`DIR`] in `files`. What an earlier run left there is gone.
    pub(crate) fn new(host: Arc<dyn Host>, files: &Path) -> Arc<Notifications> {
        let (jobs, todo) = channel();
        let dir = files.join(DIR);
        let _ = std::fs::remove_dir_all(&dir);
        Arc::new(Notifications {
            host,
            dir,
            state: Mutex::default(),
            jobs,
            todo: Mutex::new(Some(todo)),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts to pass notifications on to the guest's server, and the server's presses to the apps.
    pub(crate) fn start(self: &Arc<Self>, conn: &Connection) {
        let mut todo = self.todo.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(todo) = todo.take() else {
            return;
        };
        let (me, bus) = (Arc::clone(self), conn.clone());
        std::thread::spawn(move || {
            for job in todo {
                match job {
                    Job::Show(n) => me.show(&bus, &n),
                    Job::Close(key) => me.close(&bus, &key),
                }
            }
        });
        let (me, bus) = (Arc::clone(self), conn.clone());
        std::thread::spawn(move || {
            if let Err(e) = me.listen(&bus) {
                eprintln!("portal: warn: notifications: {e}");
            }
        });
    }

    fn add(&self, mut n: Notification) -> Result<()> {
        let key = (n.app_id.clone(), n.id.clone());
        self.store_picture(&mut n);
        let n = Arc::new(n);
        let old = self.state().shown.insert(key, Arc::clone(&n));
        if let Some(old) = old {
            remove_picture(&self.dir, &old, Some(&n));
        }
        let _ = self.jobs.send(Job::Show(Arc::clone(&n)));
        self.host.request(Request::Notify(Notification::clone(&n)))
    }

    /// Takes it out of the books, and its picture. `None` when it isn't there.
    fn forget(&self, key: &Key) -> Option<Arc<Notification>> {
        let n = self.state().shown.remove(key)?;
        remove_picture(&self.dir, &n, None);
        Some(n)
    }

    /// The app withdrew it.
    fn remove(&self, key: Key) -> Result<()> {
        if self.forget(&key).is_none() {
            return Ok(());
        }
        let _ = self.jobs.send(Job::Close(key.clone()));
        self.withdraw(key)
    }

    fn withdraw(&self, (app_id, id): Key) -> Result<()> {
        self.host.request(Request::Withdraw { app_id, id })
    }

    /// The host's notification was dismissed.
    pub(crate) fn dismissed(&self, app_id: &str, id: &str) {
        let key = (app_id.to_string(), id.to_string());
        if self.forget(&key).is_some() {
            let _ = self.jobs.send(Job::Close(key));
        }
    }

    /// Tells the app that `button` was pressed, or the notification itself. False when it isn't there.
    pub(crate) fn act(
        &self,
        conn: &Connection,
        app_id: &str,
        id: &str,
        button: Option<usize>,
        reply: Option<&str>,
    ) -> bool {
        let key = (app_id.to_string(), id.to_string());
        let Some(n) = self.state().shown.get(&key).cloned() else {
            return false;
        };
        let action = match button {
            Some(i) => match n.buttons().into_iter().nth(i) {
                Some((_, action)) => Some(action),
                None => return false,
            },
            None => n.default_action(),
        };
        if let Err(e) = tell_app(conn, &n, action.as_ref(), reply, None) {
            eprintln!("portal: warn: a notification of {app_id}: {e}");
        }
        if button.is_none() {
            // Opened, so it is done with, as on a desktop.
            self.dismissed(app_id, id);
        }
        true
    }

    fn show(&self, conn: &Connection, n: &Notification) {
        let key = (n.app_id.clone(), n.id.clone());
        let id_of = |state: &State| {
            state
                .ids
                .iter()
                .find(|(_, k)| **k == key)
                .map(|(id, _)| *id)
        };
        let replaces = id_of(&self.state());
        match notify(conn, n, replaces.unwrap_or(0)) {
            Ok(id) => {
                let mut state = self.state();
                if let Some(old) = replaces.filter(|old| *old != id) {
                    state.ids.remove(&old);
                }
                state.ids.insert(id, key);
            }
            // A guest without a server has Android's notification.
            Err(zbus::Error::MethodError(name, ..)) if name.ends_with(".ServiceUnknown") => {}
            Err(e) => eprintln!("portal: warn: {SERVER}: {e}"),
        }
    }

    fn close(&self, conn: &Connection, key: &Key) {
        let ids: Vec<u32> = {
            let mut state = self.state();
            let ids = state.ids.iter().filter(|(_, k)| *k == key);
            let ids = ids.map(|(id, _)| *id).collect();
            state.ids.retain(|_, k| k != key);
            ids
        };
        for id in ids {
            let call = (SERVER, SERVER_PATH, SERVER, "CloseNotification");
            if let Err(e) = send(conn, call, &(id,)) {
                eprintln!("portal: warn: {SERVER}: {e}");
            }
        }
    }

    /// Follows the server's signals until the bus goes.
    fn listen(&self, conn: &Connection) -> zbus::Result<()> {
        let server = Proxy::new(conn, SERVER, SERVER_PATH, SERVER)?;
        for signal in server.receive_all_signals()? {
            let member = signal.header().member().map(ToString::to_string);
            let body = signal.body();
            match member.as_deref() {
                Some("ActivationToken") => {
                    self.state().token = body.deserialize().ok();
                }
                Some("ActionInvoked") => {
                    if let Ok((id, action)) = body.deserialize::<(u32, String)>() {
                        self.pressed(conn, id, &action);
                    }
                }
                Some("NotificationClosed") => {
                    if let Ok((id, reason)) = body.deserialize::<(u32, u32)>() {
                        self.closed(id, reason);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Someone pressed it in the guest.
    fn pressed(&self, conn: &Connection, id: u32, pressed: &str) {
        let (n, token) = {
            let mut state = self.state();
            let n = state.ids.get(&id).and_then(|key| state.shown.get(key));
            let Some(n) = n.cloned() else { return };
            (n, state.token.take().filter(|t| t.0 == id).map(|t| t.1))
        };
        let action = match pressed.parse::<usize>() {
            Ok(i) => n.buttons().into_iter().nth(i).map(|b| b.1),
            Err(_) => n.default_action(),
        };
        if let Err(e) = tell_app(conn, &n, action.as_ref(), None, token.as_deref()) {
            eprintln!("portal: warn: a notification of {}: {e}", n.app_id);
        }
    }

    /// It is gone in the guest, without the app's doing.
    fn closed(&self, id: u32, reason: u32) {
        let Some(key) = self.state().ids.remove(&id) else {
            return;
        };
        // Nobody has seen one that ran out of time: it stays on Android.
        if reason != EXPIRED && self.forget(&key).is_some() {
            if let Err(e) = self.withdraw(key) {
                eprintln!("portal: warn: notification: {e}");
            }
        }
    }

    /// Writes an icon that came as data to a file, and names that in its place.
    fn store_picture(&self, n: &mut Notification) {
        let data = match n.content.get("icon").map(|v| unwrap(v)) {
            Some(Value::Structure(s)) => match s.fields() {
                [kind, data] => match string(kind) {
                    Some("bytes") => bytes(unwrap(data)),
                    Some("file-descriptor") => read(unwrap(data)),
                    _ => return,
                },
                _ => return,
            },
            _ => return,
        };
        n.content.remove("icon");
        let Some(data) = data.filter(|d| !d.is_empty()) else {
            return;
        };
        let path = self.dir.join(picture_name(n, &data));
        let written = std::fs::create_dir_all(&self.dir).and_then(|()| std::fs::write(&path, data));
        match written {
            Ok(()) => {
                let uri = Value::from(format!("file://{}", path.display()));
                if let Ok(icon) = Value::from(("file", uri)).try_to_owned() {
                    n.content.insert("icon".into(), icon);
                }
            }
            Err(e) => eprintln!("portal: warn: {}: {e}", path.display()),
        }
    }
}

/// A name of its own for each picture, as whoever shows it may keep what it read by its name.
fn picture_name(n: &Notification, data: &[u8]) -> String {
    let mut hash = DefaultHasher::new();
    (&n.app_id, &n.id, data).hash(&mut hash);
    format!("{:016x}", hash.finish())
}

/// The file of an icon that is one.
fn icon_file(n: &Notification) -> Option<&str> {
    let Value::Structure(s) = unwrap(n.content.get("icon")?) else {
        return None;
    };
    match s.fields() {
        [kind, file] if string(kind) == Some("file") => string(file)?.strip_prefix("file://"),
        _ => None,
    }
}

/// Removes the picture of `old` from `dir`, unless `new` has the same one. An app's own file stays.
fn remove_picture(dir: &Path, old: &Notification, new: Option<&Notification>) {
    if let Some(file) = icon_file(old).filter(|f| new.and_then(icon_file) != Some(f)) {
        if Path::new(file).parent() == Some(dir) {
            let _ = std::fs::remove_file(file);
        }
    }
}

fn bytes(v: &Value<'_>) -> Option<Vec<u8>> {
    let Value::Array(a) = v else { return None };
    let byte = |v: &Value<'_>| match v {
        Value::U8(b) => Some(*b),
        _ => None,
    };
    a.iter().map(byte).collect()
}

/// What is in a file descriptor, from its start, whoever read it before.
fn read(v: &Value<'_>) -> Option<Vec<u8>> {
    let Value::Fd(fd) = v else { return None };
    let fd: std::os::fd::OwnedFd = OwnedFd::from(fd.try_to_owned().ok()?).into();
    let file = std::fs::File::from(fd);
    let len = file.metadata().ok()?.len();
    if len > MAX_PICTURE {
        return None;
    }
    let mut data = vec![0; usize::try_from(len).ok()?];
    match file.read_exact_at(&mut data, 0) {
        Ok(()) => Some(data),
        // Not something to seek in.
        Err(_) => {
            data.clear();
            file.take(MAX_PICTURE).read_to_end(&mut data).ok()?;
            Some(data)
        }
    }
}

/// Calls `member` at `(name, path, interface)` without waiting for an answer: an app may take its time.
fn send<B>(
    conn: &Connection,
    (name, path, interface, member): (&str, &str, &str, &str),
    body: &B,
) -> zbus::Result<()>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
{
    let call = zbus::Message::method_call(path, member)?
        .destination(name)?
        .interface(interface)?
        .with_flags(Flags::NoReplyExpected)?
        .build(body)?;
    conn.send(&call)
}

/// Tells the app of a press: of `action`, or of a notification that has none for it.
fn tell_app(
    conn: &Connection,
    n: &Notification,
    action: Option<&Action>,
    reply: Option<&str>,
    token: Option<&str>,
) -> zbus::Result<()> {
    let mut platform: HashMap<&str, Value<'_>> = HashMap::new();
    if let Some(token) = token {
        platform.insert("activation-token", token.into());
        // GTK before 4.10.
        platform.insert("desktop-startup-id", token.into());
    }
    let path = app_path(&n.app_id);
    let app = |member| (n.app_id.as_str(), path.as_str(), APPLICATION, member);
    let target = action.and_then(|a| a.target.as_deref());
    let mut parameter: Vec<&Value<'_>> = target.into_iter().collect();
    let reply = reply.map(Value::from);

    let exported = action.and_then(|a| a.name.strip_prefix("app."));
    if let (Some(name), false) = (exported, n.app_id.is_empty()) {
        parameter.extend(&reply);
        return send(conn, app("ActivateAction"), &(name, parameter, platform));
    }
    if !n.app_id.is_empty() {
        send(conn, app("Activate"), &(&platform,))?;
    }
    let Some(action) = action else { return Ok(()) };
    let platform = Value::from(platform);
    parameter.push(&platform);
    parameter.extend(&reply);
    let body = (&n.app_id, &n.id, &action.name, parameter);
    let to = None::<zbus::names::BusName<'_>>;
    conn.emit_signal(to, OBJECT_PATH, INTERFACE, "ActionInvoked", &body)
}

fn escape(plain: &str) -> String {
    let plain = plain.replace('&', "&amp;");
    plain.replace('<', "&lt;").replace('>', "&gt;")
}

/// Gives the notification to the guest's server, in place of its `replaces`. Returns the server's id.
fn notify(conn: &Connection, n: &Notification, replaces: u32) -> zbus::Result<u32> {
    let server = Some(SERVER);
    let does: Vec<String> = conn
        .call_method(server, SERVER_PATH, server, "GetCapabilities", &())?
        .body()
        .deserialize()?;
    let plain = n.text("body").unwrap_or_default();
    let body = match n.text("markup-body").filter(|m| !m.is_empty()) {
        Some(markup) if does.iter().any(|c| c == "body-markup") => markup.to_string(),
        _ if does.iter().any(|c| c == "body-markup") => escape(plain),
        _ => plain.to_string(),
    };

    let mut actions: Vec<String> = Vec::new();
    if n.default_action().is_some() {
        actions.extend([DEFAULT.to_string(), String::new()]);
    }
    for (i, (label, _)) in n.buttons().into_iter().enumerate() {
        actions.extend([i.to_string(), label]);
    }

    let urgency: u8 = match n.text("priority") {
        Some("low") => 0,
        Some("urgent") => 2,
        _ => 1,
    };
    let mut hints: HashMap<&str, Value<'_>> = HashMap::from([("urgency", urgency.into())]);
    if !n.app_id.is_empty() {
        hints.insert("desktop-entry", n.app_id.as_str().into());
    }
    if let Some(category) = n.text("category") {
        hints.insert("category", category.into());
    }
    if n.hinted("transient") {
        hints.insert("transient", true.into());
    }
    if n.text("sound") == Some("silent") {
        hints.insert("suppress-sound", true.into());
    }
    if let Some(file) = icon_file(n) {
        hints.insert("image-path", file.into());
    }
    let icon = match n.content.get("icon").map(|v| unwrap(v)) {
        Some(Value::Structure(s)) => match s.fields() {
            [kind, names] if string(kind) == Some("themed") => match unwrap(names) {
                Value::Array(names) => names.iter().find_map(string),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    };
    let title = n.text("title").unwrap_or_default();
    let icon = icon.unwrap_or_default();
    let body = ("", replaces, icon, title, body, actions, hints, -1i32);
    conn.call_method(server, SERVER_PATH, server, "Notify", &body)?
        .body()
        .deserialize()
}

pub(crate) struct Portal {
    notifications: Arc<Notifications>,
}

impl Portal {
    pub(crate) fn new(notifications: Arc<Notifications>) -> Portal {
        Portal { notifications }
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Notification")]
impl Portal {
    fn add_notification(
        &self,
        app_id: String,
        id: String,
        notification: HashMap<String, OwnedValue>,
    ) -> zbus::fdo::Result<()> {
        let n = Notification {
            app_id,
            id,
            content: notification,
        };
        let sent = self.notifications.add(n);
        sent.map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
    }

    fn remove_notification(&self, app_id: String, id: String) -> zbus::fdo::Result<()> {
        let sent = self.notifications.remove((app_id, id));
        sent.map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
    }

    #[zbus(property)]
    fn supported_options(&self) -> HashMap<String, Value<'static>> {
        HashMap::from([
            ("category".into(), Value::from(CATEGORIES.to_vec())),
            ("button-purpose".into(), Value::from(PURPOSES.to_vec())),
        ])
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        VERSION
    }

    #[zbus(signal)]
    async fn action_invoked(
        emitter: &SignalEmitter<'_>,
        app_id: &str,
        id: &str,
        action: &str,
        parameter: Vec<Value<'_>>,
    ) -> zbus::Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Fake;
    use crate::test_support::BusGuard;
    use crate::Backend;
    use std::time::Duration;
    use zbus::blocking::connection::Builder;

    type Call = (
        u32,
        String,
        String,
        Vec<String>,
        HashMap<String, OwnedValue>,
    );

    /// A desktop's notification server, which hands on what it is asked.
    struct Server {
        calls: Sender<std::result::Result<Call, u32>>,
        next: u32,
    }

    #[zbus::interface(name = "org.freedesktop.Notifications")]
    impl Server {
        #[allow(clippy::too_many_arguments)]
        fn notify(
            &mut self,
            _app_name: String,
            replaces: u32,
            icon: String,
            _title: String,
            body: String,
            actions: Vec<String>,
            hints: HashMap<String, OwnedValue>,
            _timeout: i32,
        ) -> u32 {
            let _ = self.calls.send(Ok((replaces, icon, body, actions, hints)));
            if replaces != 0 {
                return replaces;
            }
            self.next += 1;
            self.next
        }

        fn close_notification(&self, id: u32) {
            let _ = self.calls.send(Err(id));
        }

        fn get_capabilities(&self) -> Vec<String> {
            vec!["actions".into(), "body-markup".into()]
        }
    }

    /// What an app exports for its `app.` actions.
    struct App(Sender<String>);

    #[zbus::interface(name = "org.freedesktop.Application")]
    impl App {
        fn activate(&self, _platform: HashMap<String, OwnedValue>) {
            let _ = self.0.send("up".into());
        }

        fn activate_action(
            &self,
            name: String,
            parameter: Vec<OwnedValue>,
            platform: HashMap<String, OwnedValue>,
        ) {
            let parameter: Vec<&str> = parameter.iter().filter_map(|v| string(v)).collect();
            let token = platform.get("activation-token").and_then(|v| string(v));
            let _ = self.0.send(format!("{name} {parameter:?} {token:?}"));
        }
    }

    type Content = HashMap<&'static str, Value<'static>>;

    fn content(more: Vec<(&'static str, Value<'static>)>) -> Content {
        let button = |label: &'static str, action: &'static str| {
            HashMap::from([
                ("label", Value::from(label)),
                ("action", Value::from(action)),
            ])
        };
        let mut reply = button("Reply", "app.reply");
        reply.insert("target", "room".into());
        reply.insert("purpose", "im.reply-with-text".into());
        let mut n = HashMap::from([
            ("title", Value::from("Ada")),
            ("body", Value::from("1 < 2")),
            ("default-action", Value::from("open")),
            ("default-action-target", Value::from(7i32)),
            ("buttons", Value::from(vec![reply, button("Mute", "mute")])),
        ]);
        n.extend(more);
        n
    }

    const SOON: Duration = Duration::from_secs(5);
    const APP: &str = "org.example.Chat-App";

    #[test]
    fn a_notification_is_on_both_sides_and_its_buttons_reach_the_app() {
        let Some(bus) = BusGuard::session() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let builder = || Builder::address(bus.address.as_str()).unwrap();
        let (calls, asked) = channel();
        let server = Server { calls, next: 40 };
        let desktop = builder().name(SERVER).unwrap();
        let desktop = desktop.serve_at(SERVER_PATH, server).unwrap();
        let desktop = desktop.build().unwrap();
        let (sent, heard) = channel();
        let app = builder().name(APP).unwrap();
        let app = app.serve_at("/org/example/Chat_App", App(sent)).unwrap();
        let app = app.build().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let host = Fake::new();
        let backend = Backend::new(host.clone(), tmp.path().to_path_buf());
        backend.serve_on(builder()).unwrap();
        let portal = Proxy::new(&app, crate::BUS_NAME, OBJECT_PATH, INTERFACE).unwrap();
        let mut invoked = portal.receive_signal("ActionInvoked").unwrap();
        let add = |id: &str, n: Content| {
            let added = portal.call::<_, _, ()>("AddNotification", &(APP, id, n));
            added.unwrap();
        };
        let to = None::<zbus::names::BusName<'_>>;
        let signal = |name: &str, body: (u32, &str)| {
            let sent = desktop.emit_signal(to.clone(), SERVER_PATH, SERVER, name, &body);
            sent.unwrap();
        };
        let pressed = |signal: Option<zbus::Message>| {
            let body = signal.unwrap().body();
            let (app_id, id, action, parameter): (String, String, String, Vec<OwnedValue>) =
                body.deserialize().unwrap();
            assert_eq!((app_id.as_str(), id.as_str()), (APP, "m1"));
            let last = unwrap(&parameter[parameter.len() - 1]);
            assert!(matches!(last, Value::Dict(_)), "{last:?}");
            (action, parameter.len())
        };

        let picture = Value::from(("bytes", Value::from(b"PNG".to_vec())));
        add(
            "m1",
            content(vec![("icon", picture), ("priority", "urgent".into())]),
        );
        let Request::Notify(n) = host.request(0) else {
            panic!("{:?}", host.requests());
        };
        assert_eq!((n.app_id.as_str(), n.id.as_str()), (APP, "m1"));
        let file = PathBuf::from(icon_file(&n).unwrap());
        assert_eq!(std::fs::read(&file).unwrap(), b"PNG");
        let (replaces, _, body, actions, hints) = asked.recv_timeout(SOON).unwrap().unwrap();
        assert_eq!((replaces, body.as_str()), (0, "1 &lt; 2"));
        assert_eq!(actions, ["default", "", "0", "Reply", "1", "Mute"]);
        assert_eq!(string(&hints["desktop-entry"]), Some(APP));
        assert_eq!(string(&hints["image-path"]), file.to_str());
        assert_eq!(u8::try_from(&hints["urgency"]).unwrap(), 2);

        // On Android.
        assert!(backend.notification_action(APP, "m1", Some(0), Some("hi")));
        let soon = heard.recv_timeout(SOON).unwrap();
        assert_eq!(soon, r#"reply ["room", "hi"] None"#);
        assert!(backend.notification_action(APP, "m1", Some(1), None));
        assert_eq!(heard.recv_timeout(SOON).unwrap(), "up");
        assert_eq!(pressed(invoked.next()), ("mute".into(), 1));
        assert!(!backend.notification_action(APP, "m1", Some(2), None));
        assert!(!backend.notification_action(APP, "m2", None, None));

        // In the guest.
        let themed = Value::from(("themed", Value::from(vec!["chat", "user"])));
        add("m1", content(vec![("icon", themed)]));
        let (replaces, icon, ..) = asked.recv_timeout(SOON).unwrap().unwrap();
        assert_eq!((replaces, icon.as_str()), (41, "chat"));
        assert!(!file.exists(), "a picture goes with its notification");
        signal("ActivationToken", (41, "t0ken"));
        signal("ActionInvoked", (41, "0"));
        let soon = heard.recv_timeout(SOON).unwrap();
        assert_eq!(soon, r#"reply ["room"] Some("t0ken")"#);
        signal("ActionInvoked", (41, DEFAULT));
        assert_eq!(heard.recv_timeout(SOON).unwrap(), "up");
        assert_eq!(pressed(invoked.next()), ("open".into(), 2));
        // Dismissed there.
        let closed = (41u32, 2u32);
        let sent = desktop.emit_signal(to, SERVER_PATH, SERVER, "NotificationClosed", &closed);
        sent.unwrap();
        let withdrawn = |id: &str| Request::Withdraw {
            app_id: APP.into(),
            id: id.into(),
        };
        assert_eq!(host.request(2), withdrawn("m1"));

        // Dismissed on Android, and withdrawn by the app.
        add("m3", content(vec![]));
        assert_eq!(asked.recv_timeout(SOON).unwrap().unwrap().0, 0);
        backend.notification_dismissed(APP, "m3");
        assert_eq!(asked.recv_timeout(SOON).unwrap(), Err(42));
        add("m4", content(vec![]));
        asked.recv_timeout(SOON).unwrap().unwrap();
        for _ in 0..2 {
            let gone = portal.call::<_, _, ()>("RemoveNotification", &(APP, "m4"));
            gone.unwrap();
        }
        assert_eq!(asked.recv_timeout(SOON).unwrap(), Err(43));
        assert_eq!(host.request(5), withdrawn("m4"));
        assert_eq!(host.requests().len(), 6);
    }

    #[test]
    fn a_notification_that_ran_out_of_time_in_the_guest_stays_on_android() {
        let tmp = tempfile::tempdir().unwrap();
        let host = Fake::new();
        let notifications = Notifications::new(host.clone(), tmp.path());
        for (id, reason) in [(1, EXPIRED), (2, 2)] {
            let n = Notification {
                app_id: APP.into(),
                id: id.to_string(),
                content: HashMap::new(),
            };
            notifications.add(n).unwrap();
            let key = (APP.to_string(), id.to_string());
            notifications.state().ids.insert(id, key);
            notifications.closed(id, reason);
        }
        let shown: Vec<Key> = notifications.state().shown.keys().cloned().collect();
        assert_eq!(shown, [(APP.to_string(), "1".to_string())]);
        assert_eq!(host.requests().len(), 3);
    }

    #[test]
    fn a_picture_is_read_from_its_start() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("picture");
        std::fs::write(&path, b"PNG").unwrap();
        let mut file = std::fs::File::open(&path).unwrap();
        file.read_to_end(&mut Vec::new()).unwrap();
        let notifications = Notifications::new(Fake::new(), tmp.path());
        let fd = Value::from(zbus::zvariant::Fd::from(std::os::fd::OwnedFd::from(file)));
        let icon = Value::from(("file-descriptor", fd)).try_to_owned().unwrap();
        let mut n = Notification {
            app_id: String::new(),
            id: "1".into(),
            content: HashMap::from([("icon".to_string(), icon)]),
        };
        notifications.store_picture(&mut n);
        let stored = PathBuf::from(icon_file(&n).unwrap());
        assert_eq!(std::fs::read(&stored).unwrap(), b"PNG");
        // An app's own file is not ours to remove.
        let own = Value::from(("file", Value::from(format!("file://{}", path.display()))));
        let own = Notification {
            content: HashMap::from([("icon".to_string(), own.try_to_owned().unwrap())]),
            ..n.clone()
        };
        remove_picture(&notifications.dir, &own, None);
        assert!(path.exists());
        remove_picture(&notifications.dir, &n, Some(&n));
        assert!(stored.exists());
        remove_picture(&notifications.dir, &n, None);
        assert!(!stored.exists());
    }
}
