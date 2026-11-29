//! The clipboard between the session compositor and the host compositor.
//!
//! Mutter's RemoteDesktop session has a clipboard API: `EnableClipboard`, then
//! `SelectionOwnerChanged` when a guest app copies, `SelectionRead` to read it, `SetSelection` to
//! offer the session's own selection, and `SelectionTransfer` + `SelectionWrite` +
//! `SelectionWriteDone` when a guest app pastes it. The bridge joins that to the host's
//! `wl_data_device` selection (Selkie's compositor, which shares it with Android):
//!
//! - a guest app copies text: the bridge reads it and sets it as the host selection, from a
//!   `wl_data_source` of its own;
//! - the host selection changes to one with text: the bridge offers it to the session, and a
//!   paste in the guest reads it from the host through a pipe.
//!
//! Text only (the [`TEXT_MIMES`]); images and files are Selkie #240. Each side ignores the
//! selection it set itself: the host's selection while the bridge's own source is live (the host
//! cancels that source first when anything else is copied), and Mutter's while
//! `session-is-owner` says the bridge owns it.

use super::{Remote, State, RD_SESSION, REMOTE_DESKTOP};
use std::collections::HashMap;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wayland_client::protocol::{
    wl_data_device, wl_data_device_manager, wl_data_offer, wl_data_source,
};
use wayland_client::{event_created_child, Connection, Dispatch, Proxy, QueueHandle};
use zbus::zvariant::{OwnedValue, Value};

/// Text MIME types, best first: what the bridge offers on either side, and looks for.
pub const TEXT_MIMES: [&str; 5] = [
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "TEXT",
    "STRING",
];

/// Largest text carried across (as in Selkie's compositor).
pub const MAX_TEXT: usize = 1 << 20;

/// How long either side may take to write its selection.
pub const TIMEOUT: Duration = Duration::from_secs(5);

/// What the clipboard threads hand to the present loop.
#[derive(Debug, PartialEq)]
pub enum Event {
    /// `SelectionOwnerChanged`: `ours` when the bridge's own `SetSelection` owns it.
    OwnerChanged { ours: bool, mimes: Vec<String> },
    /// `SelectionTransfer`: a guest app pastes the selection the bridge offered.
    Transfer { mime: String, serial: u32 },
    /// Text a guest app copied, read with `SelectionRead`.
    GuestText(String),
}

/// The offered MIME type to ask for text with, best first; `None` when there is no text.
pub fn text_mime(mimes: &[String]) -> Option<&str> {
    TEXT_MIMES.iter().find_map(|t| {
        mimes
            .iter()
            .find(|m| m.eq_ignore_ascii_case(t))
            .map(String::as_str)
    })
}

/// Reads `SelectionOwnerChanged`'s options.
pub fn owner_changed(opts: &HashMap<String, OwnedValue>) -> Event {
    let ours = opts
        .get("session-is-owner")
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(false);
    let mimes = opts
        .get("mime-types")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| Vec::<String>::try_from(v).ok())
        .unwrap_or_default();
    Event::OwnerChanged { ours, mimes }
}

/// `SetSelection`'s options: the bridge offers text, or (`false`) gives up the selection it owns.
pub fn set_selection_options(text: bool) -> HashMap<&'static str, Value<'static>> {
    let mut opts = HashMap::new();
    if text {
        opts.insert("mime-types", Value::from(TEXT_MIMES.to_vec()));
    }
    opts
}

fn timespec(d: Duration) -> rustix::event::Timespec {
    rustix::event::Timespec {
        tv_sec: d.as_secs() as _,
        tv_nsec: d.subsec_nanos() as _,
    }
}

/// Reads `fd` to the end, giving up past `max` bytes or `timeout`. `None` when it gave up.
pub fn read_all(fd: &OwnedFd, max: usize, timeout: Duration) -> Option<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let left = deadline.checked_duration_since(Instant::now())?;
        let mut fds = [rustix::event::PollFd::new(fd, rustix::event::PollFlags::IN)];
        match rustix::event::poll(&mut fds, Some(&timespec(left))) {
            Ok(0) => return None,
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(_) => return None,
        }
        match rustix::io::read(fd, &mut buf) {
            Ok(0) => return Some(out),
            Ok(n) => {
                if out.len() + n > max {
                    return None;
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(rustix::io::Errno::INTR | rustix::io::Errno::AGAIN) => {}
            Err(_) => return None,
        }
    }
}

/// Writes all of `data` to `fd` (blocking or not), giving up after `timeout`.
pub fn write_all(fd: &OwnedFd, mut data: &[u8], timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while !data.is_empty() {
        match rustix::io::write(fd, data) {
            Ok(n) => data = &data[n..],
            Err(rustix::io::Errno::INTR) => {}
            Err(rustix::io::Errno::AGAIN) => {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    return false;
                };
                let mut fds = [rustix::event::PollFd::new(
                    fd,
                    rustix::event::PollFlags::OUT,
                )];
                if !matches!(rustix::event::poll(&mut fds, Some(&timespec(left))), Ok(n) if n > 0) {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
    true
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    if let Err(e) = std::thread::Builder::new().name(name.into()).spawn(f) {
        eprintln!("bridge: {name}: {e}");
    }
}

fn wake(fd: &OwnedFd) {
    let _ = rustix::io::write(fd, &[1]);
}

/// A RemoteDesktop session call that returns a file descriptor.
fn call_fd<B>(
    conn: &zbus::blocking::Connection,
    rd: &str,
    method: &str,
    body: &B,
) -> Option<OwnedFd>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
{
    let reply = conn
        .call_method(Some(REMOTE_DESKTOP), rd, Some(RD_SESSION), method, body)
        .map_err(|e| eprintln!("bridge: {method}: {e}"))
        .ok()?;
    let fd: zbus::zvariant::OwnedFd = reply
        .body()
        .deserialize()
        .map_err(|e| eprintln!("bridge: {method}: {e}"))
        .ok()?;
    Some(fd.into())
}

/// The match rule for the session's clipboard signals.
pub fn signal_rule(rd: &str) -> zbus::Result<zbus::MatchRule<'static>> {
    Ok(zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(RD_SESSION)?
        .path(rd.to_string())?
        .build())
}

/// Turns the session's clipboard signals into [`Event`]s for the present loop.
pub fn watch(signals: zbus::blocking::MessageIterator, tx: Sender<Event>, wake_fd: Arc<OwnedFd>) {
    spawn("bridge-clipboard-signals", move || {
        for m in signals.flatten() {
            let header = m.header();
            let ev = match header.member().map(|m| m.as_str()) {
                Some("SelectionOwnerChanged") => m
                    .body()
                    .deserialize::<HashMap<String, OwnedValue>>()
                    .ok()
                    .map(|o| owner_changed(&o)),
                Some("SelectionTransfer") => m
                    .body()
                    .deserialize::<(String, u32)>()
                    .ok()
                    .map(|(mime, serial)| Event::Transfer { mime, serial }),
                _ => None,
            };
            if let Some(ev) = ev {
                if tx.send(ev).is_err() {
                    return;
                }
                wake(&wake_fd);
            }
        }
    });
}

/// The bridge's side of the host's `wl_data_device` selection.
#[derive(Default)]
pub struct HostClipboard {
    pub manager: Option<wl_data_device_manager::WlDataDeviceManager>,
    devices: Vec<wl_data_device::WlDataDevice>,
    /// The host's current selection, when it isn't the bridge's own, and its MIME types.
    offer: Option<(wl_data_offer::WlDataOffer, Vec<String>)>,
    /// The bridge's own source while it is the host selection.
    source: Option<wl_data_source::WlDataSource>,
    /// Whether the bridge owns the session's selection.
    session_owned: bool,
    /// A recent input serial, for `wl_data_device.set_selection`.
    pub serial: u32,
}

impl State {
    /// Makes a data device for each host seat, once the registry is known.
    pub(super) fn create_data_devices(&mut self, qh: &QueueHandle<State>) {
        let Some(m) = self.clip.manager.clone() else {
            eprintln!("bridge: the host compositor has no wl_data_device_manager; no clipboard");
            return;
        };
        for seat in &self.seats {
            self.clip.devices.push(m.get_data_device(seat, qh, ()));
        }
    }

    /// Offers the host's text selection to a new RemoteDesktop session.
    pub(super) fn clipboard_session_started(&mut self) {
        self.clip.session_owned = false;
        if self
            .clip
            .offer
            .as_ref()
            .is_some_and(|(_, m)| text_mime(m).is_some())
        {
            self.remote
                .notify("SetSelection", &(set_selection_options(true),));
        }
    }

    pub(super) fn clipboard_event(&mut self, qh: &QueueHandle<State>, ev: Event) {
        match ev {
            Event::OwnerChanged { ours: true, .. } => self.clip.session_owned = true,
            Event::OwnerChanged { ours: false, mimes } => {
                self.clip.session_owned = false;
                if let Some(mime) = text_mime(&mimes) {
                    self.read_guest(mime.to_string());
                }
            }
            Event::GuestText(text) => self.set_host_selection(qh, text),
            Event::Transfer { mime, serial } => self.transfer(&mime, serial),
        }
    }

    /// Reads the text a guest app copied, off the present loop.
    fn read_guest(&self, mime: String) {
        let conn = self.remote.conn.clone();
        let rd = self.remote.rd.to_string();
        let tx = self.clip_tx.clone();
        let wake_fd = self.wake.clone();
        spawn("bridge-clipboard-read", move || {
            let Some(fd) = call_fd(&conn, &rd, "SelectionRead", &(mime.as_str(),)) else {
                return;
            };
            if let Some(bytes) = read_all(&fd, MAX_TEXT, TIMEOUT) {
                let text = String::from_utf8_lossy(&bytes).into_owned();
                if tx.send(Event::GuestText(text)).is_ok() {
                    wake(&wake_fd);
                }
            }
        });
    }

    fn set_host_selection(&mut self, qh: &QueueHandle<State>, text: String) {
        let Some(m) = self.clip.manager.as_ref() else {
            return;
        };
        let src = m.create_data_source(qh, Arc::<str>::from(text));
        for t in TEXT_MIMES {
            src.offer(t.to_string());
        }
        for d in &self.clip.devices {
            d.set_selection(Some(&src), self.clip.serial);
        }
        // The previous source, if any, is cancelled by the host and destroyed then.
        self.clip.source = Some(src);
    }

    /// Hands the host's selection to a guest app pasting it: the host writes into a pipe, a
    /// thread copies that into the fd from `SelectionWrite`.
    fn transfer(&self, mime: &str, serial: u32) {
        let conn = self.remote.conn.clone();
        let rd = self.remote.rd.to_string();
        let pipe = self.clip.offer.as_ref().and_then(|(offer, mimes)| {
            let want = mimes
                .iter()
                .find(|m| m.eq_ignore_ascii_case(mime))
                .map(String::as_str)
                .or_else(|| text_mime(mimes))?;
            let (r, w) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).ok()?;
            offer.receive(want.to_string(), w.as_fd());
            Some(r)
        });
        spawn("bridge-clipboard-write", move || {
            let ok = pipe.is_some_and(|r| {
                let Some(bytes) = read_all(&r, MAX_TEXT, TIMEOUT) else {
                    return false;
                };
                call_fd(&conn, &rd, "SelectionWrite", &(serial,))
                    .is_some_and(|fd| write_all(&fd, &bytes, TIMEOUT))
            });
            // Dropping the write fd above ends the guest's read; then the transfer is done.
            let _ = conn.call_method(
                Some(REMOTE_DESKTOP),
                rd.as_str(),
                Some(RD_SESSION),
                "SelectionWriteDone",
                &(serial, ok),
            );
        });
    }

    fn host_selection(&mut self, offer: Option<wl_data_offer::WlDataOffer>) {
        let mimes = offer
            .as_ref()
            .and_then(|o| o.data::<Mutex<Vec<String>>>())
            .map(|m| m.lock().unwrap().clone())
            .unwrap_or_default();
        if self.clip.source.is_some() {
            // The bridge's own selection, offered back to it.
            if let Some(o) = offer {
                o.destroy();
            }
            return;
        }
        if let Some((old, _)) = self.clip.offer.take() {
            old.destroy();
        }
        let text = text_mime(&mimes).is_some();
        self.clip.offer = offer.map(|o| (o, mimes));
        if text {
            self.remote
                .notify("SetSelection", &(set_selection_options(true),));
        } else if self.clip.session_owned {
            self.remote
                .notify("SetSelection", &(set_selection_options(false),));
        }
    }
}

impl Remote {
    /// Turns on the session's clipboard (after `Start`).
    pub(super) fn enable_clipboard(&self) {
        let opts: HashMap<&str, Value> = HashMap::new();
        self.notify("EnableClipboard", &(opts,));
    }
}

impl Dispatch<wl_data_device_manager::WlDataDeviceManager, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_data_device_manager::WlDataDeviceManager,
        _: wl_data_device_manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for State {
    fn event(
        st: &mut Self,
        _: &wl_data_device::WlDataDevice,
        ev: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_device::Event::Selection { id } = ev {
            st.host_selection(id);
        }
    }

    event_created_child!(State, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, Mutex::new(Vec::new())),
    ]);
}

impl Dispatch<wl_data_offer::WlDataOffer, Mutex<Vec<String>>> for State {
    fn event(
        _: &mut Self,
        _: &wl_data_offer::WlDataOffer,
        ev: wl_data_offer::Event,
        mimes: &Mutex<Vec<String>>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_offer::Event::Offer { mime_type } = ev {
            mimes.lock().unwrap().push(mime_type);
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, Arc<str>> for State {
    fn event(
        st: &mut Self,
        src: &wl_data_source::WlDataSource,
        ev: wl_data_source::Event,
        text: &Arc<str>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match ev {
            wl_data_source::Event::Send { fd, .. } => {
                let text = text.clone();
                spawn("bridge-clipboard-send", move || {
                    write_all(&fd, text.as_bytes(), TIMEOUT);
                });
            }
            wl_data_source::Event::Cancelled => {
                if st.clip.source.as_ref().is_some_and(|s| s.id() == src.id()) {
                    st.clip.source = None;
                }
                src.destroy();
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn picks_the_offered_text_mime() {
        assert_eq!(
            text_mime(&strings(&["text/plain", "text/plain;charset=utf-8"])),
            Some("text/plain;charset=utf-8")
        );
        assert_eq!(
            text_mime(&strings(&["TEXT", "UTF8_STRING"])),
            Some("UTF8_STRING")
        );
        // The offered spelling, since that is what has to be asked for.
        assert_eq!(
            text_mime(&strings(&["Text/Plain;Charset=UTF-8"])),
            Some("Text/Plain;Charset=UTF-8")
        );
        assert_eq!(text_mime(&strings(&["image/png"])), None);
        assert_eq!(text_mime(&[]), None);
    }

    #[test]
    fn reads_owner_changed() {
        let mut o: HashMap<String, OwnedValue> = HashMap::new();
        assert_eq!(
            owner_changed(&o),
            Event::OwnerChanged {
                ours: false,
                mimes: vec![]
            }
        );
        o.insert(
            "mime-types".into(),
            OwnedValue::try_from(Value::from(vec!["text/plain", "image/png"])).unwrap(),
        );
        o.insert("session-is-owner".into(), OwnedValue::from(true));
        assert_eq!(
            owner_changed(&o),
            Event::OwnerChanged {
                ours: true,
                mimes: strings(&["text/plain", "image/png"])
            }
        );
    }

    #[test]
    fn set_selection_offers_text_or_nothing() {
        let on = set_selection_options(true);
        let mimes: Vec<String> = on["mime-types"].try_clone().unwrap().try_into().unwrap();
        assert_eq!(mimes, strings(&TEXT_MIMES));
        assert!(set_selection_options(false).is_empty());
    }

    #[test]
    fn reads_and_writes_pipes_within_limits() {
        let (r, w) = rustix::pipe::pipe().unwrap();
        assert!(write_all(&w, b"hello", Duration::from_secs(1)));
        drop(w);
        assert_eq!(
            read_all(&r, 16, Duration::from_secs(1)).as_deref(),
            Some(&b"hello"[..])
        );

        let (r, w) = rustix::pipe::pipe().unwrap();
        rustix::io::write(&w, b"0123456789").unwrap();
        drop(w);
        assert_eq!(
            read_all(&r, 4, Duration::from_secs(1)),
            None,
            "over the cap"
        );

        let (r, w) = rustix::pipe::pipe().unwrap();
        rustix::io::write(&w, b"partial").unwrap();
        assert_eq!(
            read_all(&r, 64, Duration::from_millis(50)),
            None,
            "writer never closes"
        );
        drop(w);
    }
}
