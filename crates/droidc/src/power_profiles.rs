//! A stand-in for `power-profiles-daemon` on the container's system bus, following Android's battery
//! saver.
//!
//! There is no power-profiles-daemon in the guest (and nothing it could tune), so GNOME's quick settings
//! show no power mode and apps that scale back on battery saver never hear of it. `droidc host-link`
//! serves `org.freedesktop.UPower.PowerProfiles` (and the older `net.hadess.PowerProfiles`, which
//! gnome-shell before 47 and other clients still use) with two profiles, `power-saver` and `balanced`.
//! The host's `power-save` lines (`PowerManager.isPowerSaveMode`) pick between them; `performance` is
//! not offered, since nothing here can make the device faster.
//!
//! Picking a profile in the guest is the guest's own choice until Android's saver next changes: it can't
//! turn Android's saver on or off. A `power-saver` hold (`HoldProfile`) wins over both, as the real
//! daemon's does, until it is released or its holder leaves the bus. A real power-profiles-daemon that
//! owns the name is left in charge.

use crate::error::{Error, Result};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use zbus::zvariant::{OwnedValue, Value};

pub const NAME: &str = "org.freedesktop.UPower.PowerProfiles";
pub const PATH: &str = "/org/freedesktop/UPower/PowerProfiles";
pub const LEGACY_NAME: &str = "net.hadess.PowerProfiles";
pub const LEGACY_PATH: &str = "/net/hadess/PowerProfiles";
pub const SAVER: &str = "power-saver";
pub const BALANCED: &str = "balanced";
const PROFILES: [&str; 2] = [SAVER, BALANCED];

/// A `HoldProfile` call that is still held.
#[derive(Debug, Clone, PartialEq)]
pub struct Hold {
    pub cookie: u32,
    pub profile: String,
    pub reason: String,
    pub app_id: String,
    /// The holder's unique bus name; the hold goes when it leaves.
    pub sender: String,
}

/// What decides the active profile.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct State {
    /// Android's battery saver is on.
    pub android_saver: bool,
    /// What the guest picked since Android's saver last changed.
    pub chosen: Option<String>,
    pub holds: Vec<Hold>,
    next_cookie: u32,
}

impl State {
    #[must_use]
    pub fn active(&self) -> &str {
        if self.holds.iter().any(|h| h.profile == SAVER) {
            SAVER
        } else if let Some(c) = &self.chosen {
            c
        } else if self.android_saver {
            SAVER
        } else {
            BALANCED
        }
    }

    /// Android's saver. A change drops the guest's own pick, so the guest follows Android again.
    pub fn set_android(&mut self, on: bool) {
        if self.android_saver != on {
            self.android_saver = on;
            self.chosen = None;
        }
    }

    /// The guest's pick. Like the real daemon, it releases every hold; returns their cookies.
    ///
    /// # Errors
    /// A profile that isn't served.
    pub fn choose(&mut self, profile: &str) -> std::result::Result<Vec<u32>, String> {
        if !PROFILES.contains(&profile) {
            return Err(format!("profile {profile:?} is not available"));
        }
        self.chosen = Some(profile.to_string());
        Ok(self.holds.drain(..).map(|h| h.cookie).collect())
    }

    /// A hold on `profile` for `sender`; returns its cookie.
    ///
    /// # Errors
    /// A profile other than `power-saver`.
    pub fn hold(
        &mut self,
        profile: &str,
        reason: &str,
        app_id: &str,
        sender: &str,
    ) -> std::result::Result<u32, String> {
        // The real daemon only holds performance and power-saver; there is no performance here.
        if profile != SAVER {
            return Err(format!("profile {profile:?} can't be held"));
        }
        self.next_cookie = self.next_cookie.wrapping_add(1).max(1);
        let cookie = self.next_cookie;
        self.holds.push(Hold {
            cookie,
            profile: profile.into(),
            reason: reason.into(),
            app_id: app_id.into(),
            sender: sender.into(),
        });
        Ok(cookie)
    }

    /// Releases one hold by its cookie, if `sender` (when given) made it.
    #[must_use]
    pub fn release(&mut self, cookie: u32, sender: Option<&str>) -> bool {
        let before = self.holds.len();
        self.holds
            .retain(|h| h.cookie != cookie || sender.is_some_and(|s| s != h.sender));
        self.holds.len() != before
    }

    /// Releases every hold `sender` made; returns their cookies.
    pub fn release_all_of(&mut self, sender: &str) -> Vec<u32> {
        let (gone, kept): (Vec<Hold>, Vec<Hold>) =
            self.holds.drain(..).partition(|h| h.sender == sender);
        self.holds = kept;
        gone.into_iter().map(|h| h.cookie).collect()
    }
}

type Shared = Arc<Mutex<State>>;

fn lock(s: &Shared) -> std::sync::MutexGuard<'_, State> {
    s.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn dict(pairs: &[(&str, &str)]) -> HashMap<String, OwnedValue> {
    pairs
        .iter()
        .map(|(k, v)| {
            let v = OwnedValue::try_from(Value::from(*v)).expect("a string is always owned");
            ((*k).to_string(), v)
        })
        .collect()
}

fn profiles() -> Vec<HashMap<String, OwnedValue>> {
    PROFILES
        .iter()
        .map(|p| {
            dict(&[
                ("Profile", p),
                ("Driver", "droidc"),
                ("PlatformDriver", "droidc"),
            ])
        })
        .collect()
}

fn holds(s: &State) -> Vec<HashMap<String, OwnedValue>> {
    s.holds
        .iter()
        .map(|h| {
            dict(&[
                ("Profile", &h.profile),
                ("Reason", &h.reason),
                ("ApplicationId", &h.app_id),
            ])
        })
        .collect()
}

fn failed(msg: String) -> zbus::fdo::Error {
    zbus::fdo::Error::InvalidArgs(msg)
}

/// The interface under both of its names: the macro takes the name as a literal.
macro_rules! profiles_interface {
    ($ty:ident, $iface:literal) => {
        struct $ty {
            state: Shared,
        }

        #[zbus::interface(name = $iface)]
        impl $ty {
            async fn hold_profile(
                &self,
                profile: &str,
                reason: &str,
                application_id: &str,
                #[zbus(header)] hdr: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> zbus::fdo::Result<u32> {
                let sender = hdr.sender().map(|s| s.to_string()).unwrap_or_default();
                let (cookie, before) = {
                    let mut s = lock(&self.state);
                    let before = s.active().to_string();
                    (
                        s.hold(profile, reason, application_id, &sender)
                            .map_err(failed)?,
                        before,
                    )
                };
                announce(conn, &before, &[]).await;
                Ok(cookie)
            }

            async fn release_profile(
                &self,
                cookie: u32,
                #[zbus(header)] hdr: zbus::message::Header<'_>,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> zbus::fdo::Result<()> {
                let sender = hdr.sender().map(|s| s.to_string());
                let before = {
                    let mut s = lock(&self.state);
                    let before = s.active().to_string();
                    if !s.release(cookie, sender.as_deref()) {
                        return Err(failed(format!("no hold with cookie {cookie}")));
                    }
                    before
                };
                announce(conn, &before, &[cookie]).await;
                Ok(())
            }

            #[zbus(signal)]
            async fn profile_released(
                emitter: &zbus::object_server::SignalEmitter<'_>,
                cookie: u32,
            ) -> zbus::Result<()>;

            #[zbus(property)]
            fn active_profile(&self) -> String {
                lock(&self.state).active().to_string()
            }

            #[zbus(property)]
            async fn set_active_profile(
                &self,
                profile: String,
                #[zbus(connection)] conn: &zbus::Connection,
            ) -> zbus::fdo::Result<()> {
                let (before, released) = {
                    let mut s = lock(&self.state);
                    let before = s.active().to_string();
                    (before, s.choose(&profile).map_err(failed)?)
                };
                announce(conn, &before, &released).await;
                Ok(())
            }

            #[zbus(property)]
            fn performance_inhibited(&self) -> String {
                String::new()
            }

            #[zbus(property)]
            fn performance_degraded(&self) -> String {
                String::new()
            }

            #[zbus(property)]
            fn profiles(&self) -> Vec<HashMap<String, OwnedValue>> {
                profiles()
            }

            #[zbus(property)]
            fn actions(&self) -> Vec<String> {
                Vec::new()
            }

            #[zbus(property)]
            fn active_profile_holds(&self) -> Vec<HashMap<String, OwnedValue>> {
                holds(&lock(&self.state))
            }

            #[zbus(property)]
            fn version(&self) -> String {
                format!("droidc-{}", crate::VERSION)
            }
        }
    };
}

profiles_interface!(Profiles, "org.freedesktop.UPower.PowerProfiles");
profiles_interface!(LegacyProfiles, "net.hadess.PowerProfiles");

/// Tells both interfaces' listeners what changed: the active profile when it isn't `before` any more,
/// the holds, and each released cookie. Best effort: a signal that can't go out changes nothing served.
async fn announce(conn: &zbus::Connection, before: &str, released: &[u32]) {
    let os = conn.object_server();
    if let Ok(i) = os.interface::<_, Profiles>(PATH).await {
        let (g, e) = (i.get().await, i.signal_emitter().clone());
        if g.active_profile() != before {
            let _ = g.active_profile_changed(&e).await;
        }
        let _ = g.active_profile_holds_changed(&e).await;
        for c in released {
            let _ = Profiles::profile_released(&e, *c).await;
        }
    }
    if let Ok(i) = os.interface::<_, LegacyProfiles>(LEGACY_PATH).await {
        let (g, e) = (i.get().await, i.signal_emitter().clone());
        if g.active_profile() != before {
            let _ = g.active_profile_changed(&e).await;
        }
        let _ = g.active_profile_holds_changed(&e).await;
        for c in released {
            let _ = LegacyProfiles::profile_released(&e, *c).await;
        }
    }
}

/// The served profiles. Keep it to keep serving.
pub struct Server {
    conn: zbus::blocking::Connection,
    state: Shared,
}

impl Server {
    /// Serves on `conn` (the container's system bus). Fails if a real power-profiles-daemon owns either
    /// name.
    pub fn serve(conn: zbus::blocking::Connection) -> Result<Server> {
        let ctx = |e: zbus::Error| Error::internal(format!("system bus: {e}"));
        let state: Shared = Arc::new(Mutex::new(State::default()));
        let os = conn.object_server();
        crate::dbus_properties::at(
            &os,
            PATH,
            Profiles {
                state: state.clone(),
            },
        )
        .map_err(ctx)?;
        crate::dbus_properties::at(
            &os,
            LEGACY_PATH,
            LegacyProfiles {
                state: state.clone(),
            },
        )
        .map_err(ctx)?;
        drop(os);
        use zbus::fdo::RequestNameFlags as F;
        for name in [NAME, LEGACY_NAME] {
            match conn.request_name_with_flags(name, F::DoNotQueue.into()) {
                Ok(zbus::fdo::RequestNameReply::PrimaryOwner) => {}
                Ok(_) => {
                    for taken in [NAME, LEGACY_NAME] {
                        let _ = conn.release_name(taken);
                    }
                    return Err(Error::new(
                        crate::error::ErrorKind::Locked,
                        format!("{name} is owned by another service"),
                    ));
                }
                Err(e) => return Err(ctx(e)),
            }
        }
        watch_holders(&conn, state.clone());
        Ok(Server { conn, state })
    }

    /// Takes Android's battery saver, announcing a change of profile.
    pub fn set(&self, power_save: bool) {
        let before = {
            let mut s = lock(&self.state);
            let before = s.active().to_string();
            s.set_android(power_save);
            before
        };
        zbus::block_on(announce(self.conn.inner(), &before, &[]));
    }

    /// The active profile, as served.
    pub fn active(&self) -> String {
        lock(&self.state).active().to_string()
    }
}

/// Releases a holder's holds when it leaves the bus, as the real daemon does, so a crashed app can't
/// keep the guest in power saver.
fn watch_holders(conn: &zbus::blocking::Connection, state: Shared) {
    let Ok(proxy) = zbus::blocking::fdo::DBusProxy::new(conn) else {
        return;
    };
    let Ok(changes) = proxy.receive_name_owner_changed() else {
        return;
    };
    let conn = conn.clone();
    std::thread::spawn(move || {
        for change in changes {
            let Ok(args) = change.args() else { continue };
            let name = args.name().to_string();
            if !name.starts_with(':') || args.new_owner().is_some() {
                continue;
            }
            let (before, gone) = {
                let mut s = lock(&state);
                if !s.holds.iter().any(|h| h.sender == name) {
                    continue;
                }
                let before = s.active().to_string();
                (before, s.release_all_of(&name))
            };
            zbus::block_on(announce(conn.inner(), &before, &gone));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;

    #[test]
    fn android_the_guest_and_holds_pick_the_profile() {
        let mut s = State::default();
        assert_eq!(s.active(), BALANCED);
        s.set_android(true);
        assert_eq!(s.active(), SAVER);

        // The guest's pick stands until Android's saver changes.
        assert!(s.choose(BALANCED).unwrap().is_empty());
        assert_eq!(s.active(), BALANCED);
        s.set_android(true);
        assert_eq!(s.active(), BALANCED, "no change on Android's side");
        s.set_android(false);
        assert_eq!(s.active(), BALANCED);
        assert_eq!(s.chosen, None);
        assert!(s.choose("performance").is_err());

        // A power-saver hold wins until it is released, by its holder only.
        let c = s
            .hold(SAVER, "battery low", "org.example.App", ":1.5")
            .unwrap();
        assert!(s.hold("performance", "game", "x", ":1.5").is_err());
        assert_eq!(s.active(), SAVER);
        assert!(!s.release(c, Some(":1.6")));
        assert!(s.release(c, Some(":1.5")));
        assert_eq!(s.active(), BALANCED);

        // Holds go with their holder, and with a pick in the guest.
        let a = s.hold(SAVER, "", "a", ":1.7").unwrap();
        let b = s.hold(SAVER, "", "b", ":1.8").unwrap();
        assert_eq!(s.release_all_of(":1.7"), vec![a]);
        assert_eq!(s.choose(BALANCED).unwrap(), vec![b]);
        assert!(s.holds.is_empty());
    }

    #[test]
    fn serves_the_profiles_on_a_bus() {
        let Ok(mut daemon) = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let mut addr = String::new();
        std::io::BufReader::new(daemon.stdout.take().unwrap())
            .read_line(&mut addr)
            .unwrap();
        let conn = |a: &str| {
            zbus::blocking::connection::Builder::address(a)
                .unwrap()
                .build()
                .unwrap()
        };
        let server = Server::serve(conn(addr.trim())).unwrap();
        assert!(
            Server::serve(conn(addr.trim())).is_err(),
            "the name is taken"
        );

        let client = conn(addr.trim());
        let props = "org.freedesktop.DBus.Properties";
        let get = |name: &str, path: &str, prop: &str| -> OwnedValue {
            client
                .call_method(Some(name), path, Some(props), "Get", &(name, prop))
                .unwrap()
                .body()
                .deserialize()
                .unwrap()
        };
        let active = |name: &str, path: &str| -> String {
            get(name, path, "ActiveProfile").try_into().unwrap()
        };
        assert_eq!(active(NAME, PATH), BALANCED);
        server.set(true);
        assert_eq!(active(NAME, PATH), SAVER);
        assert_eq!(active(LEGACY_NAME, LEGACY_PATH), SAVER);
        for (name, path) in [(NAME, PATH), (LEGACY_NAME, LEGACY_PATH)] {
            let all = crate::dbus_properties::get_all(&client, name, path);
            assert_eq!(
                String::try_from(all["ActiveProfile"].clone()).unwrap(),
                SAVER
            );
        }
        let listed: Vec<HashMap<String, OwnedValue>> =
            get(NAME, PATH, "Profiles").try_into().unwrap();
        assert_eq!(listed.len(), 2);

        // The guest's quick settings pick balanced.
        client
            .call_method(
                Some(NAME),
                PATH,
                Some(props),
                "Set",
                &(NAME, "ActiveProfile", Value::from(BALANCED)),
            )
            .unwrap();
        assert_eq!(server.active(), BALANCED);
        assert!(client
            .call_method(
                Some(NAME),
                PATH,
                Some(props),
                "Set",
                &(NAME, "ActiveProfile", Value::from("performance")),
            )
            .is_err());

        // A hold, then its holder leaves the bus.
        let holder = conn(addr.trim());
        let cookie: u32 = holder
            .call_method(
                Some(LEGACY_NAME),
                LEGACY_PATH,
                Some(LEGACY_NAME),
                "HoldProfile",
                &(SAVER, "test", "org.example.Test"),
            )
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        assert!(cookie > 0);
        assert_eq!(active(NAME, PATH), SAVER);
        drop(holder);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while server.active() != BALANCED && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(server.active(), BALANCED, "the hold went with its holder");

        let _ = daemon.kill();
        let _ = daemon.wait();
    }
}
