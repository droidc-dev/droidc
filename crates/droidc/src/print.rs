//! Printing from the guest's apps, handed to Android's own print screen.
//!
//! `droidc host-link` serves `org.freedesktop.impl.portal.Print` beside the FileChooser, on the same
//! name and object (see [`crate::file_chooser`]). `PreparePrint` shows nothing: the printer, the copies
//! and the pages are picked on Android, so the app gets back what it asked for (and A4 when it named no
//! paper) and renders its document. `Print` brings that as a PDF, which is copied into [`DIR`] under the
//! picks directory, where the host reads it through its side of the container's `/run`, and one `print`
//! line names it. The app is answered as soon as the line is sent: whether anything comes out of a
//! printer is then between the person and Android.

use crate::error::{Error, Result};
use crate::host_link::{GuestMsg, SendLine};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use zbus::zvariant::{OwnedFd, OwnedObjectPath, OwnedValue, Value};

pub const INTERFACE: &str = "org.freedesktop.impl.portal.Print";
/// The directory under the picks directory that holds documents on their way to Android.
pub const DIR: &str = "print";
/// Largest document handed over.
pub const MAX_BYTES: u64 = 256 << 20;
/// Longest title passed on, in characters.
const MAX_TITLE: usize = 120;

const RESPONSE_OK: u32 = 0;
const RESPONSE_OTHER: u32 = 2;

/// The document's name for Android's print queue: one line, not too long, never empty.
pub fn title(raw: &str) -> String {
    let t: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_TITLE)
        .collect();
    match t.trim() {
        "" => "Document".into(),
        t => t.into(),
    }
}

/// Copies a PDF to `dir/print/<name>`, whole or not at all.
pub fn stage(source: impl Read, dir: &Path, name: &str) -> Result<PathBuf> {
    let err = |what: &str, e: std::io::Error| Error::storage(format!("{what}: {e}"));
    let dir = dir.join(DIR);
    std::fs::create_dir_all(&dir).map_err(|e| err("print directory", e))?;
    let tmp = dir.join(format!(".{name}.new"));
    let copied = (|| {
        let mut source = source.take(MAX_BYTES + 1);
        let mut magic = Vec::new();
        source
            .by_ref()
            .take(5)
            .read_to_end(&mut magic)
            .map_err(|e| err("reading the document", e))?;
        if magic != b"%PDF-" {
            return Err(Error::invalid(
                "the document isn't a PDF, the only kind Android prints",
            ));
        }
        let mut out = std::fs::File::create(&tmp).map_err(|e| err("placing the document", e))?;
        out.write_all(&magic)
            .map_err(|e| err("copying the document", e))?;
        let n = std::io::copy(&mut source, &mut out).map_err(|e| err("copying the document", e))?;
        if n + magic.len() as u64 > MAX_BYTES {
            return Err(Error::invalid(format!(
                "the document is over {MAX_BYTES} bytes"
            )));
        }
        let to = dir.join(name);
        std::fs::rename(&tmp, &to).map_err(|e| err("placing the document", e))?;
        Ok(to)
    })();
    if copied.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    copied
}

/// What `PreparePrint` gives back for the page: the app's own, or A4 upright when it named no paper,
/// since toolkits build their page from this and expect one.
fn page_setup(given: HashMap<String, OwnedValue>) -> HashMap<String, OwnedValue> {
    if given.contains_key("Width") && given.contains_key("Height") {
        return given;
    }
    let v = |v: Value<'static>| OwnedValue::try_from(v).expect("no file descriptors");
    let mut page = given;
    for (k, val) in [
        ("Name", v("iso_a4".into())),
        ("PPDName", v("A4".into())),
        ("DisplayName", v("A4".into())),
        ("Width", v(210.0_f64.into())),
        ("Height", v(297.0_f64.into())),
    ] {
        page.insert(k.into(), val);
    }
    for k in ["MarginTop", "MarginBottom", "MarginLeft", "MarginRight"] {
        page.entry(k.into()).or_insert_with(|| v(6.35_f64.into()));
    }
    page.entry("Orientation".into())
        .or_insert_with(|| v("portrait".into()));
    page
}

pub struct Portal {
    send: SendLine,
    dir: PathBuf,
    next: AtomicU32,
}

impl Portal {
    /// `dir` is the picks directory (see [`crate::file_chooser::files_dir`]).
    pub fn new(send: SendLine, dir: PathBuf) -> Self {
        // Whatever a link before this one left: nobody asks for it any more.
        let _ = std::fs::remove_dir_all(dir.join(DIR));
        Portal {
            send,
            dir,
            next: AtomicU32::new(1),
        }
    }

    fn hand_over(&self, raw_title: &str, source: impl Read) -> Result<()> {
        let name = format!("{}.pdf", self.next.fetch_add(1, Ordering::Relaxed));
        let staged = stage(source, &self.dir, &name)?;
        (self.send)(&GuestMsg::Print {
            name,
            title: title(raw_title),
        })
        .inspect_err(|_| {
            let _ = std::fs::remove_file(staged);
        })
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Print")]
impl Portal {
    #[allow(clippy::too_many_arguments)]
    fn prepare_print(
        &self,
        _handle: OwnedObjectPath,
        _app_id: String,
        _parent_window: String,
        _title: String,
        settings: HashMap<String, OwnedValue>,
        page: HashMap<String, OwnedValue>,
        _options: HashMap<String, OwnedValue>,
    ) -> (u32, HashMap<String, OwnedValue>) {
        let results = [
            ("settings", Value::from(settings)),
            ("page-setup", Value::from(page_setup(page))),
            (
                "token",
                Value::from(self.next.fetch_add(1, Ordering::Relaxed)),
            ),
        ]
        .into_iter()
        .filter_map(|(k, v)| Some((k.to_string(), OwnedValue::try_from(v).ok()?)))
        .collect();
        (RESPONSE_OK, results)
    }

    fn print(
        &self,
        _handle: OwnedObjectPath,
        _app_id: String,
        _parent_window: String,
        title: String,
        fd: OwnedFd,
        _options: HashMap<String, OwnedValue>,
    ) -> (u32, HashMap<String, OwnedValue>) {
        let file = std::fs::File::from(std::os::fd::OwnedFd::from(fd));
        match self.hand_over(&title, file) {
            Ok(()) => (RESPONSE_OK, HashMap::new()),
            Err(e) => {
                eprintln!("host-link: print: {e}");
                (RESPONSE_OTHER, HashMap::new())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    type Sent = Arc<Mutex<Vec<String>>>;

    fn portal(dir: &Path) -> (Portal, Sent) {
        let sent: Sent = Arc::default();
        let log = Arc::clone(&sent);
        let send: SendLine = Arc::new(move |m: &GuestMsg| {
            log.lock().unwrap().push(serde_json::to_string(m).unwrap());
            Ok(())
        });
        (Portal::new(send, dir.to_path_buf()), sent)
    }

    #[test]
    fn a_title_is_one_short_line() {
        assert_eq!(title("Report\nQ3"), "Report Q3");
        assert_eq!(title(" \t"), "Document");
        assert_eq!(title(&"x".repeat(500)).len(), MAX_TITLE);
    }

    #[test]
    fn only_a_pdf_is_handed_over() {
        let tmp = tempfile::tempdir().unwrap();
        let (p, sent) = portal(tmp.path());
        p.hand_over("Letter", &b"%PDF-1.7 body"[..]).unwrap();
        assert_eq!(
            std::fs::read(tmp.path().join("print/1.pdf")).unwrap(),
            b"%PDF-1.7 body"
        );
        assert_eq!(
            sent.lock().unwrap().as_slice(),
            [r#"{"kind":"print","name":"1.pdf","title":"Letter"}"#]
        );
        assert!(p.hand_over("x", &b"%!PS-Adobe"[..]).is_err());
        assert!(p.hand_over("x", &b""[..]).is_err());
        assert_eq!(sent.lock().unwrap().len(), 1);
        assert_eq!(
            std::fs::read_dir(tmp.path().join(DIR)).unwrap().count(),
            1,
            "nothing half copied stays"
        );
        // A new link starts empty.
        drop(portal(tmp.path()));
        assert!(!tmp.path().join(DIR).exists());
    }

    #[test]
    fn a_page_without_paper_is_a4() {
        let page = page_setup(HashMap::new());
        assert_eq!(f64::try_from(&page["Width"]).unwrap(), 210.0);
        let mut own = HashMap::new();
        own.insert("Width".to_string(), OwnedValue::from(100.0_f64));
        own.insert("Height".to_string(), OwnedValue::from(50.0_f64));
        assert_eq!(page_setup(own.clone()), own);
    }

    #[test]
    fn prints_over_a_bus() {
        let Some(daemon) = crate::test_support::BusGuard::session() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let conn = || {
            zbus::blocking::connection::Builder::address(daemon.address.trim())
                .unwrap()
                .build()
                .unwrap()
        };
        let tmp = tempfile::tempdir().unwrap();
        let (p, sent) = portal(&tmp.path().join("picks"));
        let server = conn();
        let path = "/org/freedesktop/portal/desktop";
        server.object_server().at(path, p).unwrap();
        server.request_name(crate::file_chooser::BUS_NAME).unwrap();

        let client = conn();
        let handle = zbus::zvariant::ObjectPath::try_from("/t/1").unwrap();
        let none: HashMap<&str, Value> = HashMap::new();
        let settings = HashMap::from([("n-copies", Value::from("2"))]);
        let reply = client
            .call_method(
                Some(crate::file_chooser::BUS_NAME),
                path,
                Some(INTERFACE),
                "PreparePrint",
                &(&handle, "app", "", "Letter", settings, &none, &none),
            )
            .unwrap();
        let (code, results): (u32, HashMap<String, OwnedValue>) =
            reply.body().deserialize().unwrap();
        assert_eq!(code, 0);
        let back: HashMap<String, OwnedValue> = results["settings"].clone().try_into().unwrap();
        assert_eq!(<&str>::try_from(&back["n-copies"]).unwrap(), "2");

        let pdf = tmp.path().join("a.pdf");
        std::fs::write(&pdf, b"%PDF-1.4 x").unwrap();
        let file = std::fs::File::open(&pdf).unwrap();
        let fd = zbus::zvariant::Fd::from(&file);
        let reply = client
            .call_method(
                Some(crate::file_chooser::BUS_NAME),
                path,
                Some(INTERFACE),
                "Print",
                &(&handle, "app", "", "Letter", fd, &none),
            )
            .unwrap();
        let (code, _): (u32, HashMap<String, OwnedValue>) = reply.body().deserialize().unwrap();
        assert_eq!(code, 0);
        assert!(sent.lock().unwrap()[0].contains(r#""title":"Letter""#));
    }
}
