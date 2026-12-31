//! A stand-in for fprintd (`net.reactivated.Fprint`) on the container's system bus: the phone's own
//! fingerprint, face or screen lock confirms what Linux asks a finger for.
//!
//! `pam_fprintd` (sudo, polkit agents, a lock screen) asks fprintd to verify a finger. The guest has
//! no reader, so `droidc host-link` serves one device whose `VerifyStart` sends the host a
//! `verify-user` line; the host shows Android's own confirmation and answers with `user-verified`,
//! which goes out as `VerifyStatus` (`verify-match` or `verify-no-match`). No answer within
//! [`TIMEOUT`] is no match.
//!
//! No fingerprint is read, stored or enrolled here: the answer is only "the phone's owner said yes
//! just now". Every user is reported as having one finger enrolled, so PAM asks; enrolling and
//! deleting are refused, since fingerprints are managed in Android's settings. Whether the image
//! uses it is the image's choice: it has to have `pam_fprintd` in its PAM stack. A real fprintd that
//! owns the name is left in charge.

use crate::error::{Error, Result};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zbus::zvariant::OwnedObjectPath;

pub const NAME: &str = "net.reactivated.Fprint";
pub const MANAGER_PATH: &str = "/net/reactivated/Fprint/Manager";
pub const DEVICE_PATH: &str = "/net/reactivated/Fprint/Device/0";
pub const DEVICE_INTERFACE: &str = "net.reactivated.Fprint.Device";
/// The finger every user is said to have enrolled.
pub const FINGER: &str = "right-index-finger";
/// How long the host has to answer.
pub const TIMEOUT: Duration = Duration::from_secs(60);
/// A claim older than this may be taken over, so a client that died doesn't hold the device.
const STALE_CLAIM: Duration = Duration::from_secs(120);

/// Asks the host to confirm the person, by request id.
pub type Ask = Arc<dyn Fn(&str) -> Result<()> + Send + Sync>;

#[derive(Default)]
struct State {
    /// The claimer's unique bus name, and when it claimed.
    claim: Option<(String, Instant)>,
    /// The verification the host was asked about.
    pending: Option<String>,
    next: u64,
}

type Shared = Arc<Mutex<State>>;

fn lock(s: &Shared) -> std::sync::MutexGuard<'_, State> {
    s.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn failed<T>(why: &str) -> zbus::fdo::Result<T> {
    Err(zbus::fdo::Error::Failed(why.into()))
}

fn device() -> OwnedObjectPath {
    OwnedObjectPath::try_from(DEVICE_PATH).expect("a constant path")
}

struct Manager;

#[zbus::interface(name = "net.reactivated.Fprint.Manager")]
impl Manager {
    fn get_devices(&self) -> Vec<OwnedObjectPath> {
        vec![device()]
    }
    fn get_default_device(&self) -> OwnedObjectPath {
        device()
    }
}

struct Device {
    state: Shared,
    ask: Ask,
}

impl Device {
    fn claimed_by(&self, sender: &str) -> bool {
        lock(&self.state)
            .claim
            .as_ref()
            .is_some_and(|(s, _)| s == sender)
    }
}

fn sender(hdr: &zbus::message::Header<'_>) -> String {
    hdr.sender().map(|s| s.to_string()).unwrap_or_default()
}

#[zbus::interface(name = "net.reactivated.Fprint.Device")]
impl Device {
    /// Every user has the one finger, so PAM asks for it.
    fn list_enrolled_fingers(&self, _username: &str) -> Vec<String> {
        vec![FINGER.to_string()]
    }

    fn claim(
        &self,
        _username: &str,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let mut s = lock(&self.state);
        if let Some((_, at)) = &s.claim {
            if at.elapsed() < STALE_CLAIM {
                return failed("the device is already claimed");
            }
        }
        s.claim = Some((sender(&hdr), Instant::now()));
        s.pending = None;
        Ok(())
    }

    fn release(&self, #[zbus(header)] hdr: zbus::message::Header<'_>) -> zbus::fdo::Result<()> {
        if !self.claimed_by(&sender(&hdr)) {
            return failed("the device was not claimed");
        }
        let mut s = lock(&self.state);
        s.claim = None;
        s.pending = None;
        Ok(())
    }

    /// Asks the host. The answer comes as `VerifyStatus`.
    async fn verify_start(
        &self,
        _finger: &str,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> zbus::fdo::Result<()> {
        if !self.claimed_by(&sender(&hdr)) {
            return failed("the device was not claimed");
        }
        let id = {
            let mut s = lock(&self.state);
            if s.pending.is_some() {
                return failed("a verification is already running");
            }
            s.next += 1;
            let id = format!("v{}", s.next);
            s.pending = Some(id.clone());
            id
        };
        let _ = conn
            .emit_signal(
                None::<&str>,
                DEVICE_PATH,
                DEVICE_INTERFACE,
                "VerifyFingerSelected",
                &(FINGER,),
            )
            .await;
        if let Err(e) = (self.ask)(&id) {
            lock(&self.state).pending = None;
            return failed(&e.to_string());
        }
        // No answer is no match, so PAM falls back to the password.
        let (state, conn) = (self.state.clone(), conn.clone());
        std::thread::spawn(move || {
            std::thread::sleep(TIMEOUT);
            zbus::block_on(finish(&conn, &state, &id, false));
        });
        Ok(())
    }

    fn verify_stop(&self, #[zbus(header)] hdr: zbus::message::Header<'_>) -> zbus::fdo::Result<()> {
        if !self.claimed_by(&sender(&hdr)) {
            return failed("the device was not claimed");
        }
        lock(&self.state).pending = None;
        Ok(())
    }

    fn enroll_start(&self, _finger: &str) -> zbus::fdo::Result<()> {
        failed("fingerprints are enrolled in Android's settings")
    }
    fn enroll_stop(&self) -> zbus::fdo::Result<()> {
        failed("fingerprints are enrolled in Android's settings")
    }
    fn delete_enrolled_fingers(&self, _username: &str) -> zbus::fdo::Result<()> {
        failed("fingerprints are managed in Android's settings")
    }
    fn delete_enrolled_fingers2(&self) -> zbus::fdo::Result<()> {
        failed("fingerprints are managed in Android's settings")
    }

    #[zbus(property, name = "name")]
    fn name(&self) -> &str {
        "Android"
    }
    #[zbus(property, name = "num-enroll-stages")]
    fn num_enroll_stages(&self) -> i32 {
        -1
    }
    #[zbus(property, name = "scan-type")]
    fn scan_type(&self) -> &str {
        "press"
    }
    #[zbus(property, name = "finger-present")]
    fn finger_present(&self) -> bool {
        false
    }
    #[zbus(property, name = "finger-needed")]
    fn finger_needed(&self) -> bool {
        lock(&self.state).pending.is_some()
    }
}

/// Ends the verification `id` with the host's answer, if it is still the one running.
async fn finish(conn: &zbus::Connection, state: &Shared, id: &str, ok: bool) -> bool {
    {
        let mut s = lock(state);
        if s.pending.as_deref() != Some(id) {
            return false;
        }
        s.pending = None;
    }
    let result = if ok {
        "verify-match"
    } else {
        "verify-no-match"
    };
    let _ = conn
        .emit_signal(
            None::<&str>,
            DEVICE_PATH,
            DEVICE_INTERFACE,
            "VerifyStatus",
            &(result, true),
        )
        .await;
    true
}

/// The stand-in on a bus. It serves while this is kept.
pub struct Server {
    conn: zbus::blocking::Connection,
    state: Shared,
}

impl Server {
    /// Serves fprintd on `conn`, asking the host through `ask`.
    ///
    /// # Errors
    /// Another service owns the name.
    pub fn serve(conn: zbus::blocking::Connection, ask: Ask) -> Result<Server> {
        let ctx = |e: zbus::Error| Error::internal(format!("system bus: {e}"));
        let state: Shared = Arc::new(Mutex::new(State::default()));
        {
            let os = conn.object_server();
            os.at(MANAGER_PATH, Manager).map_err(ctx)?;
            os.at(
                DEVICE_PATH,
                Device {
                    state: state.clone(),
                    ask,
                },
            )
            .map_err(ctx)?;
        }
        use zbus::fdo::RequestNameFlags as F;
        match conn.request_name_with_flags(NAME, F::DoNotQueue.into()) {
            Ok(zbus::fdo::RequestNameReply::PrimaryOwner) => Ok(Server { conn, state }),
            Ok(_) => Err(Error::new(
                crate::error::ErrorKind::Locked,
                format!("{NAME} is owned by another service"),
            )),
            Err(e) => Err(ctx(e)),
        }
    }

    /// The host's answer to request `id`. False when nothing waits on it (it timed out, was
    /// stopped, or was never asked).
    pub fn answer(&self, id: &str, ok: bool) -> bool {
        zbus::block_on(finish(self.conn.inner(), &self.state, id, ok))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_verification_is_answered_by_the_host() {
        let Some(daemon) = crate::test_support::BusGuard::session() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let addr = daemon.address.clone();
        let conn = |a: &str| {
            zbus::blocking::connection::Builder::address(a)
                .unwrap()
                .build()
                .unwrap()
        };
        let asked = Arc::new(Mutex::new(Vec::<String>::new()));
        let ask: Ask = {
            let a = asked.clone();
            Arc::new(move |id: &str| {
                a.lock().unwrap().push(id.to_string());
                Ok(())
            })
        };
        let server = Server::serve(conn(addr.trim()), ask).unwrap();

        let app = conn(addr.trim());
        let call = |c: &zbus::blocking::Connection, method: &str, arg: Option<&str>| match arg {
            Some(a) => c.call_method(
                Some(NAME),
                DEVICE_PATH,
                Some(DEVICE_INTERFACE),
                method,
                &(a,),
            ),
            None => c.call_method(Some(NAME), DEVICE_PATH, Some(DEVICE_INTERFACE), method, &()),
        };
        let fingers: Vec<String> = call(&app, "ListEnrolledFingers", Some("root"))
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        assert_eq!(fingers, [FINGER]);
        assert!(
            call(&app, "VerifyStart", Some("any")).is_err(),
            "not claimed"
        );
        call(&app, "Claim", Some("root")).unwrap();
        let other = conn(addr.trim());
        assert!(
            call(&other, "Claim", Some("root")).is_err(),
            "claimed by someone else"
        );
        assert!(call(&app, "EnrollStart", Some(FINGER)).is_err());

        let proxy = zbus::blocking::Proxy::new(&app, NAME, DEVICE_PATH, DEVICE_INTERFACE).unwrap();
        let mut statuses = proxy.receive_signal("VerifyStatus").unwrap();
        call(&app, "VerifyStart", Some("any")).unwrap();
        assert!(
            call(&app, "VerifyStart", Some("any")).is_err(),
            "one at a time"
        );
        let id = asked.lock().unwrap()[0].clone();
        assert!(!server.answer("someone-else", true));
        assert!(server.answer(&id, true));
        assert!(!server.answer(&id, true), "answered once");
        let (result, done): (String, bool) = statuses.next().unwrap().body().deserialize().unwrap();
        assert_eq!((result.as_str(), done), ("verify-match", true));

        // Refused on the phone: no match.
        call(&app, "VerifyStop", None).unwrap();
        call(&app, "VerifyStart", Some("any")).unwrap();
        let id = asked.lock().unwrap()[1].clone();
        assert!(server.answer(&id, false));
        let (result, _): (String, bool) = statuses.next().unwrap().body().deserialize().unwrap();
        assert_eq!(result, "verify-no-match");

        // Stopped before the answer: the answer is for nobody.
        call(&app, "VerifyStart", Some("any")).unwrap();
        call(&app, "VerifyStop", None).unwrap();
        let id = asked.lock().unwrap()[2].clone();
        assert!(!server.answer(&id, true));
        call(&app, "Release", None).unwrap();
        call(&other, "Claim", Some("root")).unwrap();
    }
}
