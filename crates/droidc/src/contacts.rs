//! Android's contacts in the guest's own Evolution Data Server, as an address book named Android.
//!
//! GNOME Contacts, Calls and Chatty read people from Evolution Data Server. Unlike a calendar (see
//! [`crate::calendar`]) an address book can't be a file kept elsewhere, so `droidc host-link` fills
//! one: it writes a source file for a local book ([`SOURCE`]) and, over the session bus, replaces the
//! book's contents with the vCards the host writes to `/run/android/contacts/all` whenever those
//! change. With contacts not allowed (the file holds no card) the book is emptied and its source
//! taken away.
//!
//! The book is a copy: a change made in Linux is not sent to Android and is lost at the next change
//! there. An image without Evolution Data Server has nobody on the bus to ask, and nothing happens.

use crate::error::{Error, Result};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use zbus::blocking::Connection;

/// The host's file in the guest: vCards one after another, or `unknown`.
pub const FILE: &str = "/run/android/contacts/all";
/// The source's UID, and its file's stem.
pub const UID: &str = "droidc-android-contacts";
/// Evolution Data Server's address book service, less the version number its name ends in.
pub const SERVICE_PREFIX: &str = "org.gnome.evolution.dataserver.AddressBook";
const FACTORY_PATH: &str = "/org/gnome/evolution/dataserver/AddressBookFactory";
const FACTORY: &str = "org.gnome.evolution.dataserver.AddressBookFactory";
const BOOK: &str = "org.gnome.evolution.dataserver.AddressBook";
/// Every contact, in the book's query language.
const ANY: &str = "(contains \"x-evolution-any-field\" \"\")";

/// The key file Evolution Data Server reads for the book.
#[must_use]
pub fn source() -> String {
    "[Data Source]\nDisplayName=Android\nEnabled=true\nParent=local-stub\n\n\
     [Address Book]\nBackendName=local\n\n\
     [Autocomplete]\nIncludeMe=true\n"
        .to_string()
}

#[must_use]
pub fn source_path(config_home: &Path) -> PathBuf {
    config_home
        .join("evolution/sources")
        .join(format!("{UID}.source"))
}

/// The vCards in `text`, each from its `BEGIN:VCARD` to its `END:VCARD`. Anything else is dropped.
#[must_use]
pub fn cards(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur: Option<String> = None;
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.eq_ignore_ascii_case("BEGIN:VCARD") {
            cur = Some(String::new());
        }
        if let Some(c) = cur.as_mut() {
            c.push_str(line);
            c.push_str("\r\n");
            if line.eq_ignore_ascii_case("END:VCARD") {
                out.extend(cur.take());
            }
        }
    }
    out
}

/// The address book service's name on `conn`'s bus, running or startable: the prefix and a number.
fn service(conn: &Connection) -> Option<String> {
    let names = |method: &str| -> Vec<String> {
        conn.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            method,
            &(),
        )
        .ok()
        .and_then(|m| m.body().deserialize().ok())
        .unwrap_or_default()
    };
    let mut all = names("ListNames");
    all.extend(names("ListActivatableNames"));
    all.into_iter().find(|n| {
        n.strip_prefix(SERVICE_PREFIX)
            .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// Replaces the book's contents with `cards`.
fn fill(conn: &Connection, service: &str, cards: &[String]) -> Result<()> {
    let ctx = |e: zbus::Error| Error::internal(format!("contacts: {e}"));
    let (path, bus): (String, String) = conn
        .call_method(
            Some(service),
            FACTORY_PATH,
            Some(FACTORY),
            "OpenAddressBook",
            &(UID,),
        )
        .map_err(ctx)?
        .body()
        .deserialize()
        .map_err(ctx)?;
    let call = |method: &str, body: &dyn erased::Body| body.call(conn, &bus, &path, method);
    call("Open", &()).map_err(ctx)?;
    let uids: Vec<String> = conn
        .call_method(
            Some(bus.as_str()),
            path.as_str(),
            Some(BOOK),
            "GetContactListUids",
            &(ANY,),
        )
        .map_err(ctx)?
        .body()
        .deserialize()
        .map_err(ctx)?;
    if !uids.is_empty() {
        call("RemoveContacts", &(uids, 0u32)).map_err(ctx)?;
    }
    // In batches: one message with thousands of cards could pass the bus's size limit.
    for batch in cards.chunks(200) {
        call("CreateContacts", &(batch.to_vec(), 0u32)).map_err(ctx)?;
    }
    call("Close", &()).map_err(ctx)?;
    Ok(())
}

/// Method bodies of different types behind one call helper.
mod erased {
    use zbus::blocking::Connection;
    pub trait Body {
        fn call(&self, conn: &Connection, bus: &str, path: &str, method: &str) -> zbus::Result<()>;
    }
    impl<T: serde::Serialize + zbus::zvariant::DynamicType> Body for T {
        fn call(&self, conn: &Connection, bus: &str, path: &str, method: &str) -> zbus::Result<()> {
            conn.call_method(Some(bus), path, Some(super::BOOK), method, self)
                .map(|_| ())
        }
    }
}

fn digest(cards: &[String]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    cards.hash(&mut h);
    h.finish()
}

/// What [`sync`] last put in the book.
#[derive(Default)]
pub struct State {
    filled: Option<u64>,
}

/// Brings the book in step with `file`. Returns whether the book was changed. Nothing to ask on the
/// bus yet (no Evolution Data Server, or it has not seen the new source) is `Ok(false)`: the next
/// call tries again.
///
/// # Errors
/// The source file can't be written or removed, or the book refused a change.
pub fn sync(conn: &Connection, config_home: &Path, file: &Path, state: &mut State) -> Result<bool> {
    let path = source_path(config_home);
    let ctx = |e: std::io::Error| Error::storage(format!("{}: {e}", path.display()));
    let cards = cards(&std::fs::read_to_string(file).unwrap_or_default());
    if cards.is_empty() {
        if !path.exists() {
            state.filled = None;
            return Ok(false);
        }
        // Taken back: the copies go before the book does. Without the service there is nothing
        // to empty it with, so the source stays for the next try.
        let Some(service) = service(conn) else {
            return Ok(false);
        };
        fill(conn, &service, &[])?;
        std::fs::remove_file(&path).map_err(ctx)?;
        state.filled = None;
        return Ok(true);
    }
    let want = digest(&cards);
    if state.filled == Some(want) && path.exists() {
        return Ok(false);
    }
    if std::fs::read_to_string(&path).ok().as_deref() != Some(source().as_str()) {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(ctx)?;
        }
        std::fs::write(&path, source()).map_err(ctx)?;
        // Evolution Data Server has to notice the new source first.
        return Ok(false);
    }
    let Some(service) = service(conn) else {
        return Ok(false);
    };
    fill(conn, &service, &cards)?;
    state.filled = Some(want);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn cards_are_split_and_anything_else_dropped() {
        let text = "BEGIN:VCARD\nVERSION:3.0\nFN:Ada\nEND:VCARD\nBEGIN:VCARD\r\nFN:Bo\r\nEND:VCARD\r\nstray\nBEGIN:VCARD\nFN:cut off";
        let c = cards(text);
        assert_eq!(c.len(), 2);
        assert_eq!(
            c[0],
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ada\r\nEND:VCARD\r\n"
        );
        assert!(cards("unknown\n").is_empty());
    }

    /// A stand-in for Evolution Data Server's address book: one book that remembers its cards.
    struct Book;

    #[zbus::interface(name = "org.gnome.evolution.dataserver.AddressBookFactory")]
    impl Book {
        fn open_address_book(
            &self,
            uid: String,
            #[zbus(connection)] conn: &zbus::Connection,
        ) -> zbus::fdo::Result<(String, String)> {
            if uid != UID {
                return Err(zbus::fdo::Error::Failed("no such source".into()));
            }
            Ok((
                "/book".into(),
                conn.unique_name()
                    .map(ToString::to_string)
                    .unwrap_or_default(),
            ))
        }
    }

    struct Contents(Arc<Mutex<Vec<String>>>);

    #[zbus::interface(name = "org.gnome.evolution.dataserver.AddressBook")]
    impl Contents {
        fn open(&self) -> Vec<String> {
            Vec::new()
        }
        fn close(&self) {}
        fn get_contact_list_uids(&self, _query: String) -> Vec<String> {
            (0..self.0.lock().unwrap().len())
                .map(|i| i.to_string())
                .collect()
        }
        fn remove_contacts(&self, uids: Vec<String>, _opflags: u32) {
            let mut c = self.0.lock().unwrap();
            assert_eq!(uids.len(), c.len(), "every contact is removed");
            c.clear();
        }
        fn create_contacts(&self, vcards: Vec<String>, _opflags: u32) -> Vec<String> {
            self.0.lock().unwrap().extend(vcards);
            Vec::new()
        }
    }

    #[test]
    fn the_book_follows_the_hosts_file() {
        let Some(daemon) = crate::test_support::BusGuard::session() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let conn = |a: &str| {
            zbus::blocking::connection::Builder::address(a)
                .unwrap()
                .build()
                .unwrap()
        };
        let addr = daemon.address.trim().to_string();
        let held = Arc::new(Mutex::new(Vec::new()));
        let eds = conn(&addr);
        eds.object_server().at(FACTORY_PATH, Book).unwrap();
        eds.object_server()
            .at("/book", Contents(held.clone()))
            .unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let (file, config) = (tmp.path().join("all"), tmp.path().join("config"));
        let client = conn(&addr);
        let mut state = State::default();
        let card = |n: &str| format!("BEGIN:VCARD\nVERSION:3.0\nFN:{n}\nEND:VCARD\n");

        std::fs::write(&file, "unknown\n").unwrap();
        assert!(!sync(&client, &config, &file, &mut state).unwrap());
        assert!(!source_path(&config).exists(), "not allowed: no book");

        std::fs::write(&file, card("Ada") + &card("Bo")).unwrap();
        assert!(
            !sync(&client, &config, &file, &mut state).unwrap(),
            "first the source"
        );
        assert!(source_path(&config).exists());
        assert!(
            !sync(&client, &config, &file, &mut state).unwrap(),
            "no service yet"
        );
        eds.request_name("org.gnome.evolution.dataserver.AddressBook10")
            .unwrap();
        assert!(sync(&client, &config, &file, &mut state).unwrap());
        assert_eq!(held.lock().unwrap().len(), 2);
        assert!(
            !sync(&client, &config, &file, &mut state).unwrap(),
            "unchanged"
        );

        std::fs::write(&file, card("Ada")).unwrap();
        assert!(sync(&client, &config, &file, &mut state).unwrap());
        assert_eq!(
            *held.lock().unwrap(),
            ["BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ada\r\nEND:VCARD\r\n"]
        );

        std::fs::write(&file, "unknown\n").unwrap();
        assert!(sync(&client, &config, &file, &mut state).unwrap());
        assert!(held.lock().unwrap().is_empty(), "taken back: the copies go");
        assert!(!source_path(&config).exists());
    }
}
