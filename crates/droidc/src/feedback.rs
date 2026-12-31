//! A stand-in for feedbackd (`org.sigxcpu.Feedback`) on the container's session bus: haptics for
//! phone shells and apps, through the phone's own vibrator.
//!
//! Phosh, its keyboard and apps built on libfeedback ask feedbackd to buzz on a key press, a
//! notification or an incoming call; with no feedbackd in the guest (and no vibrator it could
//! drive) they are silent. `droidc host-link` serves `TriggerFeedback`, `EndFeedback` and the
//! `Haptic` interface's `Vibrate`, and turns each into a number of milliseconds written to the
//! host's `/run/android/haptics/vibrate` file, which vibrates the phone where the host made it
//! writable (a connected container). Where it isn't writable the calls still succeed and nothing
//! buzzes, as on a device without a motor.
//!
//! Only vibration: sounds and LEDs are left out (a notification's sound is Android's to play), a
//! buzz can't be cut short, and the profile is fixed at `full`, with `silent` hints honoured per
//! call. A real feedbackd that owns the name is left in charge.

use crate::error::{Error, Result};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use zbus::zvariant::OwnedValue;

pub const NAME: &str = "org.sigxcpu.Feedback";
pub const PATH: &str = "/org/sigxcpu/Feedback";
/// The host's writable file in the guest: milliseconds to vibrate for.
pub const FILE: &str = "/run/android/haptics/vibrate";
/// The longest buzz the host takes.
pub const MAX_MS: u32 = 5_000;
/// `FEEDBACK_EVENT_END_REASON_NATURAL`.
const ENDED_NATURAL: u32 = 0;

/// How long an event from the feedback theme buzzes, in milliseconds; 0 for none. Names follow
/// feedbackd's event naming spec.
#[must_use]
pub fn duration(event: &str) -> u32 {
    match event {
        "button-pressed" | "button-released" | "window-close" => 15,
        "phone-incoming-call" | "alarm-clock-elapsed" | "timeout-completed" => 1_000,
        "phone-missed-call" | "message-missed-sms" | "message-missed-notification" => 300,
        "phone-outgoing-busy" | "phone-hangup" | "phone-failure" => 200,
        "battery-caution"
        | "battery-low"
        | "message-new-sms"
        | "message-new-instant"
        | "message-new-email"
        | "message-new-cellbroadcast"
        | "bell-terminal"
        | "dialog-warning"
        | "dialog-error" => 150,
        "camera-shutter" | "camera-focus" | "screen-capture" | "message-sent-instant" => 40,
        "" => 0,
        // An event the theme doesn't know still gets a tick, as an unknown key press would.
        _ => 30,
    }
}

/// A `Vibrate` pattern (magnitude 0 to 1, milliseconds) as one buzz: the time from the first
/// vibrating step to the end of the last, gaps included, since the host takes one length.
#[must_use]
pub fn pattern_ms(pattern: &[(f64, u32)]) -> u32 {
    let first = pattern.iter().position(|(m, d)| *m > 0.0 && *d > 0);
    let last = pattern.iter().rposition(|(m, d)| *m > 0.0 && *d > 0);
    match (first, last) {
        (Some(a), Some(b)) => pattern[a..=b]
            .iter()
            .fold(0u32, |sum, (_, d)| sum.saturating_add(*d))
            .min(MAX_MS),
        _ => 0,
    }
}

/// The feedback level a call's hints ask for is `silent`.
fn silenced(hints: &HashMap<String, OwnedValue>) -> bool {
    hints
        .get("profile")
        .and_then(|v| <&str>::try_from(v).ok())
        .is_some_and(|p| p == "silent")
}

struct Feedback {
    file: PathBuf,
    next: AtomicU32,
}

impl Feedback {
    /// Never an error to the caller: a phone that won't buzz is not the app's problem.
    fn buzz(&self, ms: u32) {
        if ms > 0 {
            let _ = std::fs::write(&self.file, format!("{}\n", ms.min(MAX_MS)));
        }
    }
}

#[zbus::interface(name = "org.sigxcpu.Feedback")]
impl Feedback {
    /// Buzzes for `event`; the feedback has ended by the time its id is returned.
    async fn trigger_feedback(
        &self,
        _app_id: &str,
        event: &str,
        hints: HashMap<String, OwnedValue>,
        _timeout: i32,
        #[zbus(signal_emitter)] emitter: zbus::object_server::SignalEmitter<'_>,
    ) -> u32 {
        let id = self.next.fetch_add(1, Ordering::Relaxed).max(1);
        if !silenced(&hints) {
            self.buzz(duration(event));
        }
        let _ = Self::feedback_ended(&emitter, id, ENDED_NATURAL).await;
        id
    }

    /// Nothing to end: a buzz is over, or can't be cut short.
    fn end_feedback(&self, _id: u32) {}

    #[zbus(signal)]
    async fn feedback_ended(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        id: u32,
        reason: u32,
    ) -> zbus::Result<()>;

    #[zbus(property)]
    fn profile(&self) -> &str {
        "full"
    }
    /// Accepted and not kept: how loud the phone is stays Android's.
    #[zbus(property)]
    fn set_profile(&self, _profile: &str) {}
}

struct Haptic {
    file: PathBuf,
}

#[zbus::interface(name = "org.sigxcpu.Feedback.Haptic")]
impl Haptic {
    fn vibrate(&self, _app_id: &str, pattern: Vec<(f64, u32)>) -> bool {
        let ms = pattern_ms(&pattern);
        if ms > 0 {
            let _ = std::fs::write(&self.file, format!("{ms}\n"));
        }
        true
    }
}

/// Serves feedbackd on the session bus `conn`, writing to `file`. Keep the connection to keep serving.
///
/// # Errors
/// Another service owns the name.
pub fn serve(conn: &zbus::blocking::Connection, file: PathBuf) -> Result<()> {
    let ctx = |e: zbus::Error| Error::internal(format!("session bus: {e}"));
    {
        let os = conn.object_server();
        os.at(
            PATH,
            Feedback {
                file: file.clone(),
                next: AtomicU32::new(1),
            },
        )
        .map_err(ctx)?;
        os.at(PATH, Haptic { file }).map_err(ctx)?;
    }
    use zbus::fdo::RequestNameFlags as F;
    match conn.request_name_with_flags(NAME, F::DoNotQueue.into()) {
        Ok(zbus::fdo::RequestNameReply::PrimaryOwner) => Ok(()),
        Ok(_) => Err(Error::new(
            crate::error::ErrorKind::Locked,
            format!("{NAME} is owned by another service"),
        )),
        Err(e) => Err(ctx(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::Value;

    #[test]
    fn events_have_lengths_and_patterns_become_one_buzz() {
        assert_eq!(duration("button-pressed"), 15);
        assert_eq!(duration("phone-incoming-call"), 1_000);
        assert_eq!(duration("something-new"), 30);
        assert_eq!(duration(""), 0);
        assert_eq!(pattern_ms(&[]), 0);
        assert_eq!(pattern_ms(&[(0.0, 500)]), 0, "a pause alone");
        assert_eq!(
            pattern_ms(&[(1.0, 100), (0.0, 50), (0.5, 100), (0.0, 900)]),
            250
        );
        assert_eq!(pattern_ms(&[(1.0, u32::MAX), (1.0, 5)]), MAX_MS);
    }

    #[test]
    fn a_trigger_writes_milliseconds_to_the_hosts_file() {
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
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("vibrate");
        let server = conn(addr.trim());
        serve(&server, file.clone()).unwrap();
        assert!(
            serve(&conn(addr.trim()), file.clone()).is_err(),
            "the name is taken"
        );

        let app = conn(addr.trim());
        let trigger = |event: &str, hints: HashMap<&str, Value<'_>>| -> u32 {
            app.call_method(
                Some(NAME),
                PATH,
                Some(NAME),
                "TriggerFeedback",
                &("org.example.App", event, hints, -1i32),
            )
            .unwrap()
            .body()
            .deserialize()
            .unwrap()
        };
        let first = trigger("message-new-sms", HashMap::new());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "150\n");
        std::fs::remove_file(&file).unwrap();
        let second = trigger(
            "phone-incoming-call",
            HashMap::from([("profile", Value::from("silent"))]),
        );
        assert!(!file.exists(), "silent means no buzz");
        assert_ne!(first, second);
        app.call_method(Some(NAME), PATH, Some(NAME), "EndFeedback", &(first,))
            .unwrap();

        let ok: bool = app
            .call_method(
                Some(NAME),
                PATH,
                Some("org.sigxcpu.Feedback.Haptic"),
                "Vibrate",
                &(
                    "org.example.App",
                    vec![(1.0f64, 200u32), (0.0, 100), (1.0, 200)],
                ),
            )
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        assert!(ok);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "500\n");
    }
}
