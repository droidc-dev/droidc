//! A stand-in for `low-memory-monitor` on the container's system bus, following Android's memory.
//!
//! GLib's `GMemoryMonitor` (and through it GTK apps, WebKit and GNOME's own services) listens for
//! `org.freedesktop.LowMemoryMonitor`'s `LowMemoryWarning` and drops its caches when one comes. The real
//! daemon watches the kernel's pressure files, which an app can't read on Android. `droidc host-link`
//! owns the name instead and passes on the host's `memory` lines, so Linux apps give memory back before
//! Android closes the whole container for it. A real low-memory-monitor that owns the name is left in
//! charge.

use crate::error::{Error, Result};
use serde::Deserialize;

pub const NAME: &str = "org.freedesktop.LowMemoryMonitor";
pub const PATH: &str = "/org/freedesktop/LowMemoryMonitor";

/// How short memory is, in the levels GLib knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Level {
    /// Getting low: free what isn't used.
    Low,
    /// Low: free caches even if that costs speed.
    Medium,
    /// Android is about to close apps.
    Critical,
}

impl Level {
    /// `GMemoryMonitorWarningLevel`'s values, which the signal carries as a byte.
    #[must_use]
    pub fn byte(self) -> u8 {
        match self {
            Level::Low => 50,
            Level::Medium => 100,
            Level::Critical => 255,
        }
    }
}

struct Monitor;

#[zbus::interface(name = "org.freedesktop.LowMemoryMonitor")]
impl Monitor {
    #[zbus(signal)]
    async fn low_memory_warning(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        level: u8,
    ) -> zbus::Result<()>;
}

/// The served monitor. Keep it to keep serving.
pub struct Server {
    conn: zbus::blocking::Connection,
}

impl Server {
    /// Serves on `conn` (the container's system bus). Fails if a real low-memory-monitor owns the name.
    pub fn serve(conn: zbus::blocking::Connection) -> Result<Server> {
        let ctx = |e: zbus::Error| Error::internal(format!("system bus: {e}"));
        conn.object_server().at(PATH, Monitor).map_err(ctx)?;
        use zbus::fdo::RequestNameFlags as F;
        match conn.request_name_with_flags(NAME, F::DoNotQueue.into()) {
            Ok(zbus::fdo::RequestNameReply::PrimaryOwner) => Ok(Server { conn }),
            Ok(_) => {
                let _ = conn.release_name(NAME);
                Err(Error::new(
                    crate::error::ErrorKind::Locked,
                    format!("{NAME} is owned by another service"),
                ))
            }
            Err(e) => Err(ctx(e)),
        }
    }

    /// Tells whoever listens that memory is short.
    pub fn warn(&self, level: Level) -> Result<()> {
        self.conn
            .emit_signal(
                None::<&str>,
                PATH,
                NAME,
                "LowMemoryWarning",
                &(level.byte(),),
            )
            .map_err(|e| Error::internal(format!("system bus: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_warning_reaches_a_listener_with_glibs_level() {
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
        let server = Server::serve(conn()).unwrap();
        assert!(Server::serve(conn()).is_err(), "the name is taken");

        let client = conn();
        let proxy = zbus::blocking::Proxy::new(&client, NAME, PATH, NAME).unwrap();
        let mut signals = proxy.receive_signal("LowMemoryWarning").unwrap();
        for level in [Level::Low, Level::Medium, Level::Critical] {
            server.warn(level).unwrap();
            let got: u8 = signals.next().unwrap().body().deserialize().unwrap();
            assert_eq!(got, level.byte());
        }
    }
}
