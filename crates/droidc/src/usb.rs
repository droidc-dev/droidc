//! `droidc usb`: the USB devices Android has, and whether the guest may use them.
//!
//! A device shows up in the guest only after the person allows it in Android (see
//! `docs/design/usb.md`). `droidc usb list` asks the host (Selkie) for every device on the bus and
//! whether it is allowed; `droidc usb ask [BUS:DEV | VID:PID]` brings up Android's prompt for a device
//! that isn't and waits for the answer, the way `droidc adb pair` does. Both go through
//! [`crate::host_link`] as the `usb-list` and `usb-ask` requests described in
//! `docs/android-integration.md`.
//!
//! A selector is `BUS:DEV` in decimal as `lsusb -s` takes it (`1:5`, `001:005`) or `VID:PID` in hex as
//! `lsusb -d` takes it (`18d1:4ee0`). The two never look alike: a bus or device number has at most three
//! digits, an id exactly four. The host is asked about one device at a time by bus and device number, so
//! it never has to match ids itself; with no selector every device that isn't allowed is asked in turn.

use crate::adb::{ask_host, reply_error};
use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fmt;
use std::time::Duration;

/// How long a list waits for the host.
const LIST_WAIT: Duration = Duration::from_secs(8);
/// How long one prompt waits for the person to answer it.
const ASK_WAIT: Duration = Duration::from_secs(2 * 60);

/// One device, as the host reports it in `usb-list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    /// The bus number from Android's device name (`/dev/bus/usb/BBB/DDD`).
    pub bus: u16,
    /// The device number on that bus.
    pub dev: u16,
    pub vendor_id: u16,
    pub product_id: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    /// Whether the guest can open it now.
    pub allowed: bool,
}

impl Device {
    /// `lsusb`'s shape: `Bus 001 Device 005: ID 18d1:4ee0 Google Pixel`, then Android's answer so far.
    pub fn line(&self) -> String {
        let name = [self.manufacturer.as_deref(), self.product.as_deref()]
            .into_iter()
            .flatten()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let state = if self.allowed {
            "allowed"
        } else {
            "not allowed"
        };
        let name = if name.is_empty() {
            String::new()
        } else {
            format!(" {name}")
        };
        format!(
            "Bus {:03} Device {:03}: ID {:04x}:{:04x}{name} [{state}]",
            self.bus, self.dev, self.vendor_id, self.product_id
        )
    }
}

/// Which devices a command means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selector {
    /// `BUS:DEV`, decimal.
    Address { bus: u16, dev: u16 },
    /// `VID:PID`, hex.
    Id { vendor: u16, product: u16 },
}

impl Selector {
    pub fn parse(s: &str) -> Result<Selector> {
        let bad = || {
            Error::invalid(format!(
                "'{s}' is neither BUS:DEV (decimal, like 1:5) nor VID:PID (4 hex digits each, like 18d1:4ee0)"
            ))
        };
        let (a, b) = s.split_once(':').ok_or_else(bad)?;
        let digits = |t: &str, hex: bool| {
            !t.is_empty()
                && t.chars().all(|c| {
                    if hex {
                        c.is_ascii_hexdigit()
                    } else {
                        c.is_ascii_digit()
                    }
                })
        };
        if a.len() == 4 && b.len() == 4 && digits(a, true) && digits(b, true) {
            let hex = |t| u16::from_str_radix(t, 16).map_err(|_| bad());
            return Ok(Selector::Id {
                vendor: hex(a)?,
                product: hex(b)?,
            });
        }
        if a.len() <= 3 && b.len() <= 3 && digits(a, false) && digits(b, false) {
            let dec = |t: &str| t.parse::<u16>().map_err(|_| bad());
            return Ok(Selector::Address {
                bus: dec(a)?,
                dev: dec(b)?,
            });
        }
        Err(bad())
    }

    pub fn matches(self, d: &Device) -> bool {
        match self {
            Selector::Address { bus, dev } => d.bus == bus && d.dev == dev,
            Selector::Id { vendor, product } => d.vendor_id == vendor && d.product_id == product,
        }
    }
}

impl fmt::Display for Selector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Selector::Address { bus, dev } => write!(f, "{bus}:{dev}"),
            Selector::Id { vendor, product } => write!(f, "{vendor:04x}:{product:04x}"),
        }
    }
}

/// The `devices` of a `usb-list` reply, or why it isn't one.
pub fn parse_list(reply: &Value) -> Result<Vec<Device>> {
    if reply.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(Error::internal(reply_error(reply)));
    }
    let devices = reply
        .get("devices")
        .cloned()
        .ok_or_else(|| Error::internal("Selkie sent no device list"))?;
    serde_json::from_value(devices)
        .map_err(|e| Error::internal(format!("Selkie sent a device list droidc can't read: {e}")))
}

/// Every device the host sees.
pub fn list(socket: &str) -> Result<Vec<Device>> {
    parse_list(&ask_host(
        socket,
        &json!({"kind": "usb-list"}),
        LIST_WAIT,
        |_| {},
    )?)
}

/// Whether a `usb-ask` reply says the person allowed the device.
pub fn parse_answer(reply: &Value) -> Result<bool> {
    if reply.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(Error::internal(reply_error(reply)));
    }
    reply
        .get("allowed")
        .and_then(Value::as_bool)
        .ok_or_else(|| Error::internal("Selkie sent no answer"))
}

/// What the person answered for one device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Asked {
    #[serde(flatten)]
    pub device: Device,
    /// Allowed before the request, so Android showed nothing.
    pub already: bool,
}

/// The devices `selector` means that aren't allowed yet (all of them with no selector), or why there are
/// none to ask. A selected device that is already allowed is returned too, so the caller can say so.
pub fn targets(devices: &[Device], selector: Option<Selector>) -> Result<Vec<Device>> {
    let picked: Vec<Device> = devices
        .iter()
        .filter(|d| selector.is_none_or(|s| s.matches(d)))
        .cloned()
        .collect();
    match selector {
        Some(s) if picked.is_empty() => Err(Error::not_found(format!(
            "no USB device {s} on the bus (droidc usb list shows what there is)"
        ))),
        _ => Ok(picked),
    }
}

/// Asks the host to prompt for each of `selector`'s devices that isn't allowed, one at a time, and
/// returns every picked device with the answer as `allowed`. `on_progress` gets the host's messages.
pub fn ask(
    socket: &str,
    selector: Option<Selector>,
    mut on_progress: impl FnMut(&str),
) -> Result<Vec<Asked>> {
    let picked = targets(&list(socket)?, selector)?;
    let mut out = Vec::new();
    for mut device in picked {
        let already = device.allowed;
        if !already {
            on_progress(&format!(
                "Asking Android to allow Bus {:03} Device {:03} ({:04x}:{:04x})…",
                device.bus, device.dev, device.vendor_id, device.product_id
            ));
            let reply = ask_host(
                socket,
                &json!({"kind": "usb-ask", "bus": device.bus, "dev": device.dev}),
                ASK_WAIT,
                &mut on_progress,
            )?;
            device.allowed = parse_answer(&reply)?;
        }
        out.push(Asked { device, already });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(bus: u16, dev: u16, vid: u16, pid: u16, allowed: bool) -> Device {
        Device {
            bus,
            dev,
            vendor_id: vid,
            product_id: pid,
            manufacturer: None,
            product: None,
            serial: None,
            allowed,
        }
    }

    #[test]
    fn selectors() {
        assert_eq!(
            Selector::parse("1:5").unwrap(),
            Selector::Address { bus: 1, dev: 5 }
        );
        assert_eq!(
            Selector::parse("001:005").unwrap(),
            Selector::Address { bus: 1, dev: 5 }
        );
        assert_eq!(
            Selector::parse("18d1:4ee0").unwrap(),
            Selector::Id {
                vendor: 0x18d1,
                product: 0x4ee0
            }
        );
        // Four digits are an id even when they look decimal.
        assert_eq!(
            Selector::parse("0001:0005").unwrap(),
            Selector::Id {
                vendor: 1,
                product: 5
            }
        );
        for bad in [
            "",
            "1",
            "1:",
            ":5",
            "1:2:3",
            "18d1:4ee",
            "18d1:4ee0f",
            "a:5",
            "1:b",
            "x8d1:4ee0",
            "1234:12",
            "12345:1",
            "+1:5",
            "-1:5",
            " 1:5",
            "1: 5",
        ] {
            assert!(Selector::parse(bad).is_err(), "{bad}");
        }
        // 999 is a valid decimal and fits a u16; the message names the selector.
        assert_eq!(
            Selector::parse("999:999").unwrap(),
            Selector::Address { bus: 999, dev: 999 }
        );
        assert!(Selector::parse("zz")
            .unwrap_err()
            .to_string()
            .contains("'zz'"));
    }

    #[test]
    fn selectors_match_and_print() {
        let d = dev(1, 5, 0x18d1, 0x4ee0, false);
        let a = Selector::Address { bus: 1, dev: 5 };
        let i = Selector::Id {
            vendor: 0x18d1,
            product: 0x4ee0,
        };
        assert!(a.matches(&d) && i.matches(&d));
        assert!(!Selector::Address { bus: 1, dev: 6 }.matches(&d));
        assert!(!Selector::Address { bus: 2, dev: 5 }.matches(&d));
        assert!(!Selector::Id {
            vendor: 0x18d1,
            product: 0x4ee1
        }
        .matches(&d));
        assert!(!Selector::Id {
            vendor: 0x18d2,
            product: 0x4ee0
        }
        .matches(&d));
        assert_eq!(a.to_string(), "1:5");
        assert_eq!(i.to_string(), "18d1:4ee0");
        assert_eq!(
            Selector::Id {
                vendor: 1,
                product: 0xa
            }
            .to_string(),
            "0001:000a"
        );
    }

    #[test]
    fn lines_follow_lsusb() {
        let mut d = dev(1, 5, 0x18d1, 0x4ee0, true);
        assert_eq!(d.line(), "Bus 001 Device 005: ID 18d1:4ee0 [allowed]");
        d.manufacturer = Some("Google".into());
        d.product = Some(" Pixel 9 ".into());
        d.allowed = false;
        assert_eq!(
            d.line(),
            "Bus 001 Device 005: ID 18d1:4ee0 Google Pixel 9 [not allowed]"
        );
        d.manufacturer = Some("  ".into());
        assert_eq!(
            d.line(),
            "Bus 001 Device 005: ID 18d1:4ee0 Pixel 9 [not allowed]"
        );
        d.manufacturer = None;
        d.product = None;
        d.bus = 12;
        d.dev = 123;
        d.vendor_id = 0x0b05;
        assert_eq!(d.line(), "Bus 012 Device 123: ID 0b05:4ee0 [not allowed]");
    }

    #[test]
    fn list_replies() {
        let v = json!({"kind":"reply","id":1,"ok":true,"devices":[
            {"bus":1,"dev":5,"vendor_id":0x18d1,"product_id":0x4ee0,"manufacturer":"Google",
             "product":"Pixel","serial":"ABC","allowed":false,"future":1},
            {"bus":2,"dev":1,"vendor_id":0x1d6b,"product_id":2,"allowed":true}]});
        let d = parse_list(&v).unwrap();
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].serial.as_deref(), Some("ABC"));
        assert!(!d[0].allowed && d[1].allowed);
        assert_eq!(d[1].manufacturer, None);
        assert_eq!(parse_list(&json!({"ok":true,"devices":[]})).unwrap(), []);

        let e = parse_list(&json!({"ok":false,"error":"no USB host"}))
            .unwrap_err()
            .to_string();
        assert_eq!(e, "internal: no USB host");
        assert!(parse_list(&json!({"ok":true}))
            .unwrap_err()
            .to_string()
            .contains("no device list"));
        let e = parse_list(&json!({"ok":true,"devices":[{"bus":1}]}))
            .unwrap_err()
            .to_string();
        assert!(e.contains("can't read"), "{e}");
        // A missing ok is a refusal, not a list.
        assert!(parse_list(&json!({"devices":[]})).is_err());
    }

    #[test]
    fn answers() {
        assert!(parse_answer(&json!({"ok":true,"allowed":true})).unwrap());
        assert!(!parse_answer(&json!({"ok":true,"allowed":false})).unwrap());
        assert_eq!(
            parse_answer(&json!({"ok":false,"error":"gone"}))
                .unwrap_err()
                .to_string(),
            "internal: gone"
        );
        assert!(parse_answer(&json!({"ok":true})).is_err());
        assert!(parse_answer(&json!({"allowed":true})).is_err());
        assert!(parse_answer(&json!({"ok":true,"allowed":"yes"})).is_err());
    }

    #[test]
    fn targets_pick_by_selector() {
        let all = vec![
            dev(1, 5, 0x18d1, 0x4ee0, false),
            dev(1, 6, 0x18d1, 0x4ee0, true),
            dev(2, 1, 0x1d6b, 2, false),
        ];
        assert_eq!(targets(&all, None).unwrap(), all);
        assert_eq!(
            targets(&all, Selector::parse("18d1:4ee0").ok()).unwrap(),
            all[..2]
        );
        assert_eq!(
            targets(&all, Selector::parse("2:1").ok()).unwrap(),
            all[2..]
        );
        assert!(targets(&[], None).unwrap().is_empty());
        let e = targets(&all, Selector::parse("3:1").ok())
            .unwrap_err()
            .to_string();
        assert!(e.contains("no USB device 3:1"), "{e}");
    }

    #[test]
    fn asked_serializes_flat() {
        let a = Asked {
            device: dev(1, 5, 0x18d1, 0x4ee0, true),
            already: false,
        };
        assert_eq!(
            serde_json::to_value(&a).unwrap(),
            json!({"bus":1,"dev":5,"vendor_id":0x18d1,"product_id":0x4ee0,"allowed":true,
                   "already":false})
        );
    }
}
