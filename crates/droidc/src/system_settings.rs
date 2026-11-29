//! `droidc system-settings`: stand-ins for `systemd-hostnamed`, `systemd-timedated` and
//! `systemd-localed` on the system bus.
//!
//! The guest has no systemd to activate them, so `hostnamectl`, `timedatectl`, `localectl` and GNOME
//! Settings' About, Date & Time and Region panels find nothing. This serves the three names
//! (`org.freedesktop.hostname1`, `org.freedesktop.timedate1`, `org.freedesktop.locale1`) from the files
//! their real daemons read, and writes the same files when asked, so a real daemon (a guest that boots
//! systemd) sees the same settings:
//!
//! - **hostname1:** `/etc/hostname`, `/etc/machine-info` (pretty name, icon, chassis, deployment,
//!   location, hardware vendor and model) and `os-release`. Android owns the kernel's hostname, so
//!   `SetHostname` is refused; `SetStaticHostname` writes `/etc/hostname` for the next start.
//!   `DROIDC_CHASSIS`, `DROIDC_HARDWARE_VENDOR` and `DROIDC_HARDWARE_MODEL` (from the host) fill in what
//!   `machine-info` doesn't say.
//! - **timedate1:** `TZ` (glibc reads it first), else the zone `/etc/localtime` links to, else
//!   `/etc/timezone`. Android owns the clock and the zone, so setting the time or another zone is
//!   refused, and so is turning NTP off; the zone list comes from the image's `tzdata.zi`.
//! - **locale1:** `/etc/locale.conf` (else the `LANG` and `LC_*` this process was started with) and the
//!   keyboard in `/etc/vconsole.conf` (its `KEYMAP` and `XKB*` keys, else
//!   `/etc/X11/xorg.conf.d/00-keyboard.conf`); setters write `locale.conf` and `vconsole.conf`.
//!
//! GNOME Settings and `hostnamectl --json` read these. Plain `hostnamectl`, `timedatectl` and
//! `localectl` still stop at `Properties.GetAll` with an empty interface name, which zbus refuses, as
//! with `loginctl` and the logind stand-in (droidc#49).
//!
//! Each name is claimed on its own: one a real daemon already owns is left to it. There is no polkit
//! check, as everything on this bus is the container's one user.

use crate::error::{Error, ErrorKind, Result};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use zbus::fdo;
use zbus::message::Header;
use zbus::object_server::{ObjectServer, SignalEmitter};
use zbus::zvariant::{OwnedValue, Value};
use zbus::Connection;

pub const HOSTNAME1: &str = "org.freedesktop.hostname1";
pub const TIMEDATE1: &str = "org.freedesktop.timedate1";
pub const LOCALE1: &str = "org.freedesktop.locale1";
const HOSTNAME1_PATH: &str = "/org/freedesktop/hostname1";
const TIMEDATE1_PATH: &str = "/org/freedesktop/timedate1";
const LOCALE1_PATH: &str = "/org/freedesktop/locale1";

/// Unset, for systemd's time properties (`USEC_INFINITY`).
const USEC_INFINITY: u64 = u64::MAX;
/// No vsock address (`VMADDR_CID_ANY`).
const NO_VSOCK_CID: u32 = u32::MAX;

/// The chassis types hostnamed accepts.
const CHASSIS: &[&str] = &[
    "desktop",
    "laptop",
    "convertible",
    "server",
    "tablet",
    "handset",
    "watch",
    "embedded",
    "vm",
    "container",
];

/// The variables `locale.conf` may set, in localed's order.
const LOCALE_KEYS: &[&str] = &[
    "LANG",
    "LANGUAGE",
    "LC_CTYPE",
    "LC_NUMERIC",
    "LC_TIME",
    "LC_COLLATE",
    "LC_MONETARY",
    "LC_MESSAGES",
    "LC_PAPER",
    "LC_NAME",
    "LC_ADDRESS",
    "LC_TELEPHONE",
    "LC_MEASUREMENT",
    "LC_IDENTIFICATION",
];

/// Where the files live (`/` but in tests) and what the host said when this started.
#[derive(Debug, Clone, Default)]
pub struct System {
    pub root: PathBuf,
    /// `TZ`, `LANG`, `LC_*` and the `DROIDC_*` hints, as this process got them.
    pub env: BTreeMap<String, String>,
}

impl System {
    /// The real system: `/` and this process's environment.
    pub fn current() -> System {
        System {
            root: PathBuf::from("/"),
            env: std::env::vars().collect(),
        }
    }

    fn path(&self, p: &str) -> PathBuf {
        self.root.join(p.trim_start_matches('/'))
    }

    fn read(&self, p: &str) -> Option<String> {
        fs::read_to_string(self.path(p)).ok()
    }

    fn env(&self, k: &str) -> Option<&str> {
        self.env
            .get(k)
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    }

    fn os_release(&self) -> Vec<(String, String)> {
        self.read("/etc/os-release")
            .or_else(|| self.read("/usr/lib/os-release"))
            .map(|s| parse_assignments(&s))
            .unwrap_or_default()
    }

    fn machine_info(&self) -> Vec<(String, String)> {
        self.read("/etc/machine-info")
            .map(|s| parse_assignments(&s))
            .unwrap_or_default()
    }

    fn machine_info_value(&self, key: &str) -> Option<String> {
        lookup(&self.machine_info(), key)
    }

    /// Sets (or, with an empty value, removes) one `machine-info` variable, keeping the rest.
    fn set_machine_info(&self, key: &str, value: &str) -> fdo::Result<()> {
        let old = self.read("/etc/machine-info").unwrap_or_default();
        write_file(
            &self.path("/etc/machine-info"),
            &set_assignment(&old, key, value),
        )
    }
}

fn lookup(vars: &[(String, String)], key: &str) -> Option<String> {
    vars.iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.clone())
        .filter(|v| !v.is_empty())
}

/// `KEY=value` lines of an os-release style file (shell quoting, `#` comments).
pub fn parse_assignments(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let k = k.trim();
        if k.is_empty() || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        out.push((k.to_string(), unquote(v.trim())));
    }
    out
}

fn unquote(v: &str) -> String {
    let mut out = String::new();
    let mut chars = v.chars();
    let mut quote = None;
    while let Some(c) = chars.next() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (Some('\''), c) => out.push(c),
            (_, '\\') => {
                if let Some(n) = chars.next() {
                    out.push(n);
                }
            }
            (None, c) if c.is_whitespace() => break,
            (_, c) => out.push(c),
        }
    }
    out
}

/// `value`, quoted for an os-release style file when it needs it.
fn quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.,:/@+%".contains(c))
    {
        return value.to_string();
    }
    let mut out = String::from('"');
    for c in value.chars() {
        if matches!(c, '"' | '\\' | '$' | '`') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// `text` with `key` set to `value` (in place, else appended), or removed when `value` is empty.
fn set_assignment(text: &str, key: &str, value: &str) -> String {
    let mut out = String::new();
    let mut done = false;
    for line in text.lines() {
        let is_key = line
            .trim()
            .split_once('=')
            .is_some_and(|(k, _)| k.trim() == key);
        if is_key {
            if !done && !value.is_empty() {
                out.push_str(&format!("{key}={}\n", quote(value)));
            }
            done = true;
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !done && !value.is_empty() {
        out.push_str(&format!("{key}={}\n", quote(value)));
    }
    out
}

/// Writes `text` to `path` through a temporary file, so a reader never sees half of it. An empty
/// `text` removes the file.
fn write_file(path: &Path, text: &str) -> fdo::Result<()> {
    let fail = |e: std::io::Error| fdo::Error::Failed(format!("{}: {e}", path.display()));
    if text.trim().is_empty() {
        return match fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(fail(e)),
            _ => Ok(()),
        };
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(fail)?;
    }
    let tmp = path.with_extension("droidc-tmp");
    fs::write(&tmp, text).map_err(fail)?;
    fs::rename(&tmp, path).map_err(fail)
}

fn uname() -> (String, String, String, String) {
    let u = rustix::system::uname();
    let s = |c: &std::ffi::CStr| c.to_string_lossy().into_owned();
    (
        s(u.sysname()),
        s(u.nodename()),
        s(u.release()),
        s(u.version()),
    )
}

/// A 128-bit id from its 32 hex digits (dashes allowed), or none.
fn id128(text: Option<String>) -> Vec<u8> {
    let hex: String = text
        .unwrap_or_default()
        .trim()
        .chars()
        .filter(|c| *c != '-')
        .collect();
    if hex.len() != 32 {
        return Vec::new();
    }
    (0..16)
        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16))
        .collect::<std::result::Result<_, _>>()
        .unwrap_or_default()
}

/// Microseconds since the epoch at the start of a `YYYY-MM-DD` day, as hostnamed reports
/// `SUPPORT_END`.
fn date_usec(date: &str) -> Option<u64> {
    let mut it = date.trim().splitn(3, '-');
    let y: i64 = it.next()?.parse().ok()?;
    let m: i64 = it.next()?.parse().ok()?;
    let d: i64 = it.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // Days from civil (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days).ok().map(|d| d * 86_400 * 1_000_000)
}

/// A hostname `/etc/hostname` may hold: one to 64 letters, digits, `-` and `.`, as hostnamed checks.
fn valid_hostname(h: &str) -> bool {
    (1..=64).contains(&h.len())
        && !h.starts_with(['-', '.'])
        && !h.ends_with(['-', '.'])
        && !h.contains("..")
        && h.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
}

/// `org.freedesktop.hostname1`.
pub struct Hostname {
    pub sys: System,
}

impl Hostname {
    fn static_name(&self) -> String {
        self.sys
            .read("/etc/hostname")
            .and_then(|s| {
                s.lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty() && !l.starts_with('#'))
                    .map(str::to_string)
            })
            .unwrap_or_default()
    }

    fn kernel_hostname(&self) -> String {
        self.sys
            .read("/proc/sys/kernel/hostname")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| uname().1)
    }

    fn chassis_value(&self) -> String {
        self.sys
            .machine_info_value("CHASSIS")
            .or_else(|| self.sys.env("DROIDC_CHASSIS").map(str::to_string))
            .filter(|c| CHASSIS.contains(&c.as_str()))
            .unwrap_or_default()
    }

    fn describe_json(&self) -> serde_json::Value {
        let (kname, _, krelease, kversion) = uname();
        let os = self.sys.os_release();
        serde_json::json!({
            "Hostname": self.kernel_hostname(),
            "StaticHostname": self.static_name(),
            "PrettyHostname": self.sys.machine_info_value("PRETTY_HOSTNAME"),
            "DefaultHostname": lookup(&os, "DEFAULT_HOSTNAME").unwrap_or_else(|| "localhost".into()),
            "HostnameSource": self.source(),
            "IconName": self.icon_value(),
            "Chassis": self.chassis_value(),
            "Deployment": self.sys.machine_info_value("DEPLOYMENT"),
            "Location": self.sys.machine_info_value("LOCATION"),
            "KernelName": kname,
            "KernelRelease": krelease,
            "KernelVersion": kversion,
            "OperatingSystemPrettyName": lookup(&os, "PRETTY_NAME"),
            "OperatingSystemCPEName": lookup(&os, "CPE_NAME"),
            "OperatingSystemHomeURL": lookup(&os, "HOME_URL"),
            "HardwareVendor": self.hardware("HARDWARE_VENDOR", "DROIDC_HARDWARE_VENDOR"),
            "HardwareModel": self.hardware("HARDWARE_MODEL", "DROIDC_HARDWARE_MODEL"),
        })
    }

    fn source(&self) -> &'static str {
        let s = self.static_name();
        if s.is_empty() {
            "default"
        } else if s == self.kernel_hostname() {
            "static"
        } else {
            "transient"
        }
    }

    fn icon_value(&self) -> String {
        self.sys.machine_info_value("ICON_NAME").unwrap_or_else(|| {
            match self.chassis_value().as_str() {
                "" => "computer".into(),
                "handset" => "phone".into(),
                c => format!("computer-{c}"),
            }
        })
    }

    fn hardware(&self, key: &str, env: &str) -> String {
        self.sys
            .machine_info_value(key)
            .or_else(|| self.sys.env(env).map(str::to_string))
            .unwrap_or_default()
    }
}

#[zbus::interface(name = "org.freedesktop.hostname1")]
impl Hostname {
    /// The kernel's hostname belongs to Android.
    async fn set_hostname(&self, _hostname: &str, _interactive: bool) -> fdo::Result<()> {
        Err(fdo::Error::NotSupported(
            "Android owns the running hostname; set the static one instead".into(),
        ))
    }

    async fn set_static_hostname(
        &self,
        hostname: &str,
        _interactive: bool,
        #[zbus(signal_emitter)] e: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        if !hostname.is_empty() && !valid_hostname(hostname) {
            return Err(fdo::Error::InvalidArgs(format!(
                "invalid static hostname '{hostname}'"
            )));
        }
        let text = if hostname.is_empty() {
            String::new()
        } else {
            format!("{hostname}\n")
        };
        write_file(&self.sys.path("/etc/hostname"), &text)?;
        let _ = self.static_hostname_changed(&e).await;
        let _ = self.hostname_source_changed(&e).await;
        Ok(())
    }

    async fn set_pretty_hostname(
        &self,
        name: &str,
        _interactive: bool,
        #[zbus(signal_emitter)] e: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        if name.chars().any(char::is_control) {
            return Err(fdo::Error::InvalidArgs("invalid pretty hostname".into()));
        }
        self.sys.set_machine_info("PRETTY_HOSTNAME", name)?;
        let _ = self.pretty_hostname_changed(&e).await;
        Ok(())
    }

    async fn set_icon_name(
        &self,
        icon: &str,
        _interactive: bool,
        #[zbus(signal_emitter)] e: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        if !icon
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        {
            return Err(fdo::Error::InvalidArgs(format!(
                "invalid icon name '{icon}'"
            )));
        }
        self.sys.set_machine_info("ICON_NAME", icon)?;
        let _ = self.icon_name_changed(&e).await;
        Ok(())
    }

    async fn set_chassis(
        &self,
        chassis: &str,
        _interactive: bool,
        #[zbus(signal_emitter)] e: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        if !chassis.is_empty() && !CHASSIS.contains(&chassis) {
            return Err(fdo::Error::InvalidArgs(format!(
                "invalid chassis '{chassis}'"
            )));
        }
        self.sys.set_machine_info("CHASSIS", chassis)?;
        let _ = self.chassis_changed(&e).await;
        let _ = self.icon_name_changed(&e).await;
        Ok(())
    }

    async fn set_deployment(
        &self,
        deployment: &str,
        _interactive: bool,
        #[zbus(signal_emitter)] e: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        if deployment
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(fdo::Error::InvalidArgs("invalid deployment".into()));
        }
        self.sys.set_machine_info("DEPLOYMENT", deployment)?;
        let _ = self.deployment_changed(&e).await;
        Ok(())
    }

    async fn set_location(
        &self,
        location: &str,
        _interactive: bool,
        #[zbus(signal_emitter)] e: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        if location.chars().any(char::is_control) {
            return Err(fdo::Error::InvalidArgs("invalid location".into()));
        }
        self.sys.set_machine_info("LOCATION", location)?;
        let _ = self.location_changed(&e).await;
        Ok(())
    }

    #[zbus(name = "GetProductUUID")]
    async fn get_product_uuid(&self, _interactive: bool) -> fdo::Result<Vec<u8>> {
        Err(fdo::Error::NotSupported(
            "Android doesn't give apps a product UUID".into(),
        ))
    }

    async fn get_hardware_serial(&self) -> fdo::Result<String> {
        Err(fdo::Error::NotSupported(
            "Android doesn't give apps a hardware serial".into(),
        ))
    }

    /// What `hostnamectl --json` shows.
    async fn describe(&self) -> String {
        self.describe_json().to_string()
    }

    #[zbus(property)]
    async fn hostname(&self) -> String {
        self.kernel_hostname()
    }

    #[zbus(property)]
    async fn static_hostname(&self) -> String {
        self.static_name()
    }

    #[zbus(property)]
    async fn pretty_hostname(&self) -> String {
        self.sys
            .machine_info_value("PRETTY_HOSTNAME")
            .unwrap_or_default()
    }

    #[zbus(property)]
    async fn default_hostname(&self) -> String {
        lookup(&self.sys.os_release(), "DEFAULT_HOSTNAME").unwrap_or_else(|| "localhost".into())
    }

    #[zbus(property)]
    async fn hostname_source(&self) -> String {
        self.source().into()
    }

    #[zbus(property)]
    async fn icon_name(&self) -> String {
        self.icon_value()
    }

    #[zbus(property)]
    async fn chassis(&self) -> String {
        self.chassis_value()
    }

    #[zbus(property)]
    async fn chassis_asset_tag(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    async fn deployment(&self) -> String {
        self.sys
            .machine_info_value("DEPLOYMENT")
            .unwrap_or_default()
    }

    #[zbus(property)]
    async fn location(&self) -> String {
        self.sys.machine_info_value("LOCATION").unwrap_or_default()
    }

    #[zbus(property)]
    async fn kernel_name(&self) -> String {
        uname().0
    }

    #[zbus(property)]
    async fn kernel_release(&self) -> String {
        uname().2
    }

    #[zbus(property)]
    async fn kernel_version(&self) -> String {
        uname().3
    }

    #[zbus(property)]
    async fn operating_system_pretty_name(&self) -> String {
        lookup(&self.sys.os_release(), "PRETTY_NAME").unwrap_or_default()
    }

    #[zbus(property, name = "OperatingSystemCPEName")]
    async fn operating_system_cpe_name(&self) -> String {
        lookup(&self.sys.os_release(), "CPE_NAME").unwrap_or_default()
    }

    #[zbus(property, name = "OperatingSystemHomeURL")]
    async fn operating_system_home_url(&self) -> String {
        lookup(&self.sys.os_release(), "HOME_URL").unwrap_or_default()
    }

    #[zbus(property)]
    async fn operating_system_support_end(&self) -> u64 {
        lookup(&self.sys.os_release(), "SUPPORT_END")
            .and_then(|d| date_usec(&d))
            .unwrap_or(USEC_INFINITY)
    }

    #[zbus(property)]
    async fn operating_system_release_data(&self) -> Vec<String> {
        self.sys
            .os_release()
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect()
    }

    #[zbus(property)]
    async fn machine_information_data(&self) -> Vec<String> {
        self.sys
            .machine_info()
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect()
    }

    #[zbus(property)]
    async fn hardware_vendor(&self) -> String {
        self.hardware("HARDWARE_VENDOR", "DROIDC_HARDWARE_VENDOR")
    }

    #[zbus(property)]
    async fn hardware_model(&self) -> String {
        self.hardware("HARDWARE_MODEL", "DROIDC_HARDWARE_MODEL")
    }

    #[zbus(property)]
    async fn firmware_version(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    async fn firmware_vendor(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    async fn firmware_date(&self) -> u64 {
        USEC_INFINITY
    }

    #[zbus(property, name = "MachineID")]
    async fn machine_id(&self) -> Vec<u8> {
        id128(self.sys.read("/etc/machine-id"))
    }

    #[zbus(property, name = "BootID")]
    async fn boot_id(&self) -> Vec<u8> {
        id128(self.sys.read("/proc/sys/kernel/random/boot_id"))
    }

    #[zbus(property, name = "VSockCID")]
    async fn vsock_cid(&self) -> u32 {
        NO_VSOCK_CID
    }
}

/// `org.freedesktop.timedate1`.
pub struct Timedate {
    pub sys: System,
}

/// A zone name from a `TZ` value: `America/Denver`, `:America/Denver` or a path into zoneinfo. A POSIX
/// rule (`MST7MDT`) is not a name and gives none.
fn zone_from_tz(tz: &str) -> Option<String> {
    let tz = tz.trim().trim_start_matches(':');
    let name = match tz.find("zoneinfo/") {
        Some(i) => &tz[i + "zoneinfo/".len()..],
        None if tz.starts_with('/') => return None,
        None => tz,
    };
    let looks_like_name = !name.is_empty()
        && (name.contains('/') || !name.chars().any(|c| c.is_ascii_digit()) || name == "UTC")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/_-+".contains(c));
    looks_like_name.then(|| name.to_string())
}

impl Timedate {
    /// `TZ` first, as glibc reads it before `/etc/localtime`, so this is the zone the session's apps
    /// show; then the zone `/etc/localtime` links to, then `/etc/timezone`.
    fn timezone_value(&self) -> String {
        if let Some(z) = self.sys.env("TZ").and_then(zone_from_tz) {
            return z;
        }
        if let Ok(target) = fs::read_link(self.sys.path("/etc/localtime")) {
            if let Some(z) = zone_from_tz(&target.to_string_lossy()) {
                return z;
            }
        }
        self.sys
            .read("/etc/timezone")
            .and_then(|s| zone_from_tz(s.lines().next().unwrap_or("")))
            .unwrap_or_else(|| "UTC".into())
    }

    /// Zone names from the image's tzdata: `tzdata.zi`'s zones and links, else `zone1970.tab`.
    fn zones(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if let Some(zi) = self.sys.read("/usr/share/zoneinfo/tzdata.zi") {
            for line in zi.lines() {
                let mut f = line.split_whitespace();
                match f.next() {
                    Some("Z") => out.extend(f.next().map(str::to_string)),
                    Some("L") => out.extend(f.nth(1).map(str::to_string)),
                    _ => {}
                }
            }
        } else if let Some(tab) = self.sys.read("/usr/share/zoneinfo/zone1970.tab") {
            for line in tab.lines().filter(|l| !l.starts_with('#')) {
                out.extend(line.split('\t').nth(2).map(str::to_string));
            }
        }
        out.push("UTC".into());
        out.sort();
        out.dedup();
        out
    }
}

const ANDROID_CLOCK: &str =
    "Android sets the time and time zone; change them in Android's settings";

#[zbus::interface(name = "org.freedesktop.timedate1")]
impl Timedate {
    async fn set_time(
        &self,
        _usec_utc: i64,
        _relative: bool,
        _interactive: bool,
    ) -> fdo::Result<()> {
        Err(fdo::Error::NotSupported(ANDROID_CLOCK.into()))
    }

    /// Accepted only for the zone already in use.
    async fn set_timezone(&self, timezone: &str, _interactive: bool) -> fdo::Result<()> {
        if timezone == self.timezone_value() {
            Ok(())
        } else {
            Err(fdo::Error::NotSupported(ANDROID_CLOCK.into()))
        }
    }

    #[zbus(name = "SetLocalRTC")]
    async fn set_local_rtc(
        &self,
        local_rtc: bool,
        _fix_system: bool,
        _interactive: bool,
    ) -> fdo::Result<()> {
        if local_rtc {
            Err(fdo::Error::NotSupported(
                "there is no hardware clock to keep in local time here".into(),
            ))
        } else {
            Ok(())
        }
    }

    /// Android keeps the clock synchronized; asking for that is fine, turning it off is not.
    #[zbus(name = "SetNTP")]
    async fn set_ntp(&self, use_ntp: bool, _interactive: bool) -> fdo::Result<()> {
        if use_ntp {
            Ok(())
        } else {
            Err(fdo::Error::NotSupported(ANDROID_CLOCK.into()))
        }
    }

    async fn list_timezones(&self) -> Vec<String> {
        self.zones()
    }

    #[zbus(property)]
    async fn timezone(&self) -> String {
        self.timezone_value()
    }

    #[zbus(property, name = "LocalRTC")]
    async fn local_rtc(&self) -> bool {
        false
    }

    #[zbus(property, name = "CanNTP")]
    async fn can_ntp(&self) -> bool {
        true
    }

    #[zbus(property, name = "NTP")]
    async fn ntp(&self) -> bool {
        true
    }

    #[zbus(property, name = "NTPSynchronized")]
    async fn ntp_synchronized(&self) -> bool {
        true
    }

    #[zbus(property, name = "TimeUSec")]
    async fn time_usec(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX))
            .unwrap_or(0)
    }

    /// There is no RTC to read; 0 makes timedatectl say "n/a".
    #[zbus(property, name = "RTCTimeUSec")]
    async fn rtc_time_usec(&self) -> u64 {
        0
    }
}

/// `org.freedesktop.locale1`.
pub struct Locale {
    pub sys: System,
}

impl Locale {
    fn locale_value(&self) -> Vec<String> {
        let vars: Vec<(String, String)> = match self.sys.read("/etc/locale.conf") {
            Some(text) => parse_assignments(&text),
            None => LOCALE_KEYS
                .iter()
                .filter_map(|k| self.sys.env(k).map(|v| (k.to_string(), v.to_string())))
                .collect(),
        };
        LOCALE_KEYS
            .iter()
            .filter_map(|k| lookup(&vars, k).map(|v| format!("{k}={v}")))
            .collect()
    }

    fn vconsole(&self, key: &str) -> Option<String> {
        self.sys
            .read("/etc/vconsole.conf")
            .and_then(|s| lookup(&parse_assignments(&s), key))
    }

    /// An X11 keyboard setting: `vconsole.conf`'s `XKB*`, else the `00-keyboard.conf` older localeds
    /// wrote.
    fn x11(&self, vconsole_key: &str, xorg_option: &str) -> String {
        self.vconsole(vconsole_key)
            .or_else(|| {
                let conf = self.sys.read("/etc/X11/xorg.conf.d/00-keyboard.conf")?;
                conf.lines().find_map(|l| {
                    let mut f = l.split('"').map(str::trim);
                    (f.next()? == "Option" && f.next()? == xorg_option)
                        .then(|| f.nth(1).map(str::to_string))
                        .flatten()
                })
            })
            .unwrap_or_default()
    }

    fn set_vconsole(&self, pairs: &[(&str, &str)]) -> fdo::Result<()> {
        let mut text = self.sys.read("/etc/vconsole.conf").unwrap_or_default();
        for (k, v) in pairs {
            text = set_assignment(&text, k, v);
        }
        write_file(&self.sys.path("/etc/vconsole.conf"), &text)
    }
}

fn keyboard_word(v: &str) -> bool {
    v.chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_.,:+()".contains(c))
}

#[zbus::interface(name = "org.freedesktop.locale1")]
impl Locale {
    /// Replaces `/etc/locale.conf` with `locale` (`KEY=value` entries; unknown keys are refused).
    async fn set_locale(
        &self,
        locale: Vec<String>,
        _interactive: bool,
        #[zbus(signal_emitter)] e: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let mut text = String::new();
        let mut set: BTreeMap<&str, String> = BTreeMap::new();
        for entry in &locale {
            let (k, v) = entry.split_once('=').unwrap_or((entry.as_str(), ""));
            let Some(key) = LOCALE_KEYS.iter().find(|x| **x == k) else {
                return Err(fdo::Error::InvalidArgs(format!(
                    "unknown locale variable '{k}'"
                )));
            };
            if v.is_empty() || !v.chars().all(|c| c.is_ascii_graphic() && c != '"') {
                return Err(fdo::Error::InvalidArgs(format!(
                    "invalid value for {k}: '{v}'"
                )));
            }
            set.insert(key, v.to_string());
        }
        for k in LOCALE_KEYS {
            if let Some(v) = set.get(k) {
                text.push_str(&format!("{k}={}\n", quote(v)));
            }
        }
        write_file(&self.sys.path("/etc/locale.conf"), &text)?;
        let _ = self.locale_changed(&e).await;
        Ok(())
    }

    async fn set_v_console_keyboard(
        &self,
        keymap: &str,
        keymap_toggle: &str,
        _convert: bool,
        _interactive: bool,
        #[zbus(signal_emitter)] e: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        if !keyboard_word(keymap) || !keyboard_word(keymap_toggle) {
            return Err(fdo::Error::InvalidArgs("invalid keymap".into()));
        }
        self.set_vconsole(&[("KEYMAP", keymap), ("KEYMAP_TOGGLE", keymap_toggle)])?;
        let _ = self.v_console_keymap_changed(&e).await;
        let _ = self.v_console_keymap_toggle_changed(&e).await;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn set_x11_keyboard(
        &self,
        layout: &str,
        model: &str,
        variant: &str,
        options: &str,
        _convert: bool,
        _interactive: bool,
        #[zbus(signal_emitter)] e: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        if ![layout, model, variant, options]
            .iter()
            .all(|v| keyboard_word(v))
        {
            return Err(fdo::Error::InvalidArgs("invalid keyboard setting".into()));
        }
        self.set_vconsole(&[
            ("XKBLAYOUT", layout),
            ("XKBMODEL", model),
            ("XKBVARIANT", variant),
            ("XKBOPTIONS", options),
        ])?;
        let _ = self.x11_layout_changed(&e).await;
        let _ = self.x11_model_changed(&e).await;
        let _ = self.x11_variant_changed(&e).await;
        let _ = self.x11_options_changed(&e).await;
        Ok(())
    }

    #[zbus(property)]
    async fn locale(&self) -> Vec<String> {
        self.locale_value()
    }

    #[zbus(property, name = "VConsoleKeymap")]
    async fn v_console_keymap(&self) -> String {
        self.vconsole("KEYMAP").unwrap_or_default()
    }

    #[zbus(property, name = "VConsoleKeymapToggle")]
    async fn v_console_keymap_toggle(&self) -> String {
        self.vconsole("KEYMAP_TOGGLE").unwrap_or_default()
    }

    #[zbus(property, name = "X11Layout")]
    async fn x11_layout(&self) -> String {
        self.x11("XKBLAYOUT", "XkbLayout")
    }

    #[zbus(property, name = "X11Model")]
    async fn x11_model(&self) -> String {
        self.x11("XKBMODEL", "XkbModel")
    }

    #[zbus(property, name = "X11Variant")]
    async fn x11_variant(&self) -> String {
        self.x11("XKBVARIANT", "XkbVariant")
    }

    #[zbus(property, name = "X11Options")]
    async fn x11_options(&self) -> String {
        self.x11("XKBOPTIONS", "XkbOptions")
    }
}

struct SettingsProperties;

impl SettingsProperties {
    fn interface(path: &str, requested: &str) -> Option<&'static str> {
        if !requested.is_empty() {
            return Some(match requested {
                HOSTNAME1 => HOSTNAME1,
                TIMEDATE1 => TIMEDATE1,
                LOCALE1 => LOCALE1,
                _ => return None,
            });
        }
        match path {
            HOSTNAME1_PATH => Some(HOSTNAME1),
            TIMEDATE1_PATH => Some(TIMEDATE1),
            LOCALE1_PATH => Some(LOCALE1),
            _ => None,
        }
    }
}

#[zbus::interface(name = "org.freedesktop.DBus.Properties")]
impl SettingsProperties {
    async fn get(
        &self,
        interface_name: &str,
        property_name: &str,
        #[zbus(object_server)] server: &ObjectServer,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<OwnedValue> {
        let path = header.path().ok_or(zbus::Error::MissingField)?;
        let interface = Self::interface(path.as_str(), interface_name)
            .ok_or_else(|| fdo::Error::UnknownInterface(interface_name.into()))?;
        match interface {
            HOSTNAME1 => {
                crate::dbus_properties::get::<Hostname>(
                    interface,
                    property_name,
                    server,
                    connection,
                    &header,
                    &emitter,
                )
                .await
            }
            TIMEDATE1 => {
                crate::dbus_properties::get::<Timedate>(
                    interface,
                    property_name,
                    server,
                    connection,
                    &header,
                    &emitter,
                )
                .await
            }
            LOCALE1 => {
                crate::dbus_properties::get::<Locale>(
                    interface,
                    property_name,
                    server,
                    connection,
                    &header,
                    &emitter,
                )
                .await
            }
            _ => unreachable!(),
        }
    }

    async fn get_all(
        &self,
        interface_name: &str,
        #[zbus(object_server)] server: &ObjectServer,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<BTreeMap<String, OwnedValue>> {
        let path = header.path().ok_or(zbus::Error::MissingField)?;
        let interface = Self::interface(path.as_str(), interface_name)
            .ok_or_else(|| fdo::Error::UnknownInterface(interface_name.into()))?;
        let properties = match interface {
            HOSTNAME1 => {
                crate::dbus_properties::get_all::<Hostname>(
                    interface, server, connection, &header, &emitter,
                )
                .await?
            }
            TIMEDATE1 => {
                crate::dbus_properties::get_all::<Timedate>(
                    interface, server, connection, &header, &emitter,
                )
                .await?
            }
            LOCALE1 => {
                crate::dbus_properties::get_all::<Locale>(
                    interface, server, connection, &header, &emitter,
                )
                .await?
            }
            _ => unreachable!(),
        };
        Ok(properties.into_iter().collect())
    }

    async fn set(
        &self,
        interface_name: &str,
        property_name: &str,
        _value: Value<'_>,
        #[zbus(object_server)] server: &ObjectServer,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let path = header.path().ok_or(zbus::Error::MissingField)?;
        let interface = Self::interface(path.as_str(), interface_name)
            .ok_or_else(|| fdo::Error::UnknownInterface(interface_name.into()))?;
        match interface {
            HOSTNAME1 => {
                crate::dbus_properties::set::<Hostname>(
                    interface,
                    property_name,
                    server,
                    connection,
                    &header,
                    &emitter,
                )
                .await
            }
            TIMEDATE1 => {
                crate::dbus_properties::set::<Timedate>(
                    interface,
                    property_name,
                    server,
                    connection,
                    &header,
                    &emitter,
                )
                .await
            }
            LOCALE1 => {
                crate::dbus_properties::set::<Locale>(
                    interface,
                    property_name,
                    server,
                    connection,
                    &header,
                    &emitter,
                )
                .await
            }
            _ => unreachable!(),
        }
    }
}

/// Serves the three objects on the bus at `address` and claims each name a real daemon doesn't own.
/// Returns the connection and the names it got. Fails with kind `locked` when it got none.
pub fn serve(
    address: &str,
    sys: System,
) -> Result<(zbus::blocking::Connection, Vec<&'static str>)> {
    let ctx = |e: zbus::Error| Error::internal(format!("system-settings: {e}"));
    let conn = zbus::blocking::connection::Builder::address(address)
        .map_err(ctx)?
        .serve_at(HOSTNAME1_PATH, Hostname { sys: sys.clone() })
        .map_err(ctx)?
        .serve_at(TIMEDATE1_PATH, Timedate { sys: sys.clone() })
        .map_err(ctx)?
        .serve_at(LOCALE1_PATH, Locale { sys })
        .map_err(ctx)?
        .build()
        .map_err(ctx)?;
    for path in [HOSTNAME1_PATH, TIMEDATE1_PATH, LOCALE1_PATH] {
        crate::dbus_properties::replace(&conn, path, SettingsProperties).map_err(ctx)?;
    }
    use zbus::fdo::RequestNameFlags as F;
    let mut got = Vec::new();
    for name in [HOSTNAME1, TIMEDATE1, LOCALE1] {
        match conn.request_name_with_flags(name, F::DoNotQueue.into()) {
            Ok(zbus::fdo::RequestNameReply::PrimaryOwner) => got.push(name),
            Ok(_) => eprintln!("droidc system-settings: {name} is already owned; leaving it"),
            Err(e) => return Err(ctx(e)),
        }
    }
    if got.is_empty() {
        return Err(Error::new(
            ErrorKind::Locked,
            "hostname1, timedate1 and locale1 are all owned already",
        ));
    }
    Ok((conn, got))
}

/// `droidc system-settings`: serve on `$DBUS_SYSTEM_BUS_ADDRESS` until killed.
pub fn run() -> Result<i32> {
    let address = std::env::var("DBUS_SYSTEM_BUS_ADDRESS")
        .ok()
        .filter(|a| !a.is_empty())
        .ok_or_else(|| Error::invalid("DBUS_SYSTEM_BUS_ADDRESS is not set"))?;
    let _conn = match serve(&address, System::current()) {
        Ok(c) => c,
        Err(e) if e.kind == ErrorKind::Locked => {
            eprintln!("droidc system-settings: {e}; leaving the existing services in charge");
            return Ok(0);
        }
        Err(e) => return Err(e),
    };
    loop {
        std::thread::park();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sys(d: &Path, env: &[(&str, &str)]) -> System {
        System {
            root: d.to_path_buf(),
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    fn put(d: &Path, p: &str, text: &str) {
        let p = d.join(p.trim_start_matches('/'));
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    #[test]
    fn assignments_parse_and_round_trip() {
        let v = parse_assignments(
            "# c\nNAME=\"Bluefin LTS\"\nID=bluefin\nX='a b'\nY=\"q\\\"t\"\nbad line\n",
        );
        assert_eq!(lookup(&v, "NAME").as_deref(), Some("Bluefin LTS"));
        assert_eq!(lookup(&v, "ID").as_deref(), Some("bluefin"));
        assert_eq!(lookup(&v, "X").as_deref(), Some("a b"));
        assert_eq!(lookup(&v, "Y").as_deref(), Some("q\"t"));
        let t = set_assignment("A=1\nPRETTY_HOSTNAME=old\n", "PRETTY_HOSTNAME", "Sam's Tab");
        assert_eq!(t, "A=1\nPRETTY_HOSTNAME=\"Sam's Tab\"\n");
        assert_eq!(
            lookup(&parse_assignments(&t), "PRETTY_HOSTNAME").as_deref(),
            Some("Sam's Tab")
        );
        assert_eq!(set_assignment(&t, "PRETTY_HOSTNAME", ""), "A=1\n");
        assert_eq!(set_assignment("", "CHASSIS", "tablet"), "CHASSIS=tablet\n");
    }

    #[test]
    fn ids_dates_and_hostnames() {
        assert_eq!(
            id128(Some("0123456789abcdef0123456789abcdef\n".into())).len(),
            16
        );
        assert_eq!(
            id128(Some("01234567-89ab-cdef-0123-456789abcdef".into()))[..2],
            [0x01, 0x23]
        );
        assert!(id128(Some("nope".into())).is_empty());
        assert_eq!(date_usec("1970-01-02"), Some(86_400_000_000));
        assert_eq!(date_usec("2035-05-31"), Some(2_064_182_400_000_000));
        assert_eq!(date_usec("2035-13-01"), None);
        assert!(valid_hostname("galaxy-tab.local"));
        assert!(!valid_hostname("-x") && !valid_hostname("a b") && !valid_hostname(""));
    }

    #[test]
    fn zones_from_tz_links_and_tzdata() {
        assert_eq!(
            zone_from_tz(":America/Denver").as_deref(),
            Some("America/Denver")
        );
        assert_eq!(
            zone_from_tz("/usr/share/zoneinfo/Europe/Berlin").as_deref(),
            Some("Europe/Berlin")
        );
        assert_eq!(
            zone_from_tz("../usr/share/zoneinfo/UTC").as_deref(),
            Some("UTC")
        );
        assert_eq!(zone_from_tz("MST7MDT"), None);
        assert_eq!(zone_from_tz("/etc/localtime"), None);

        let d = tempfile::tempdir().unwrap();
        // A copy rather than a link names no zone; TZ does.
        put(d.path(), "/etc/localtime", "TZif");
        let t = Timedate {
            sys: sys(d.path(), &[("TZ", "America/Denver")]),
        };
        assert_eq!(t.timezone_value(), "America/Denver");
        fs::remove_file(d.path().join("etc/localtime")).unwrap();
        std::os::unix::fs::symlink(
            "../usr/share/zoneinfo/Asia/Tokyo",
            d.path().join("etc/localtime"),
        )
        .unwrap();
        // TZ still wins, as it does for the session's apps.
        assert_eq!(t.timezone_value(), "America/Denver");
        let t = Timedate {
            sys: sys(d.path(), &[]),
        };
        assert_eq!(t.timezone_value(), "Asia/Tokyo");
        put(
            d.path(),
            "/usr/share/zoneinfo/tzdata.zi",
            "# v\nZ America/Denver -6:59:56 - LMT 1883\nR US 1918 o - Mar\nL America/Denver US/Mountain\n",
        );
        assert_eq!(t.zones(), ["America/Denver", "US/Mountain", "UTC"]);
    }

    #[test]
    fn hostname_reads_and_writes_the_standard_files() {
        let d = tempfile::tempdir().unwrap();
        put(d.path(), "/etc/hostname", "# x\ntab\n");
        put(d.path(), "/proc/sys/kernel/hostname", "localhost\n");
        put(
            d.path(),
            "/etc/os-release",
            "PRETTY_NAME=\"Bluefin LTS\"\nSUPPORT_END=2035-05-31\n",
        );
        let h = Hostname {
            sys: sys(
                d.path(),
                &[
                    ("DROIDC_CHASSIS", "tablet"),
                    ("DROIDC_HARDWARE_VENDOR", "samsung"),
                    ("DROIDC_HARDWARE_MODEL", "SM-X930"),
                ],
            ),
        };
        assert_eq!(h.static_name(), "tab");
        assert_eq!(h.source(), "transient");
        assert_eq!(h.chassis_value(), "tablet");
        assert_eq!(h.icon_value(), "computer-tablet");
        let j = h.describe_json();
        assert_eq!(j["HardwareModel"], "SM-X930");
        assert_eq!(j["OperatingSystemPrettyName"], "Bluefin LTS");
        // machine-info wins over the host's hints.
        h.sys.set_machine_info("CHASSIS", "convertible").unwrap();
        h.sys
            .set_machine_info("PRETTY_HOSTNAME", "Sam's Tab")
            .unwrap();
        assert_eq!(h.chassis_value(), "convertible");
        assert_eq!(
            fs::read_to_string(d.path().join("etc/machine-info")).unwrap(),
            "CHASSIS=convertible\nPRETTY_HOSTNAME=\"Sam's Tab\"\n"
        );
    }

    #[test]
    fn locale_follows_locale_conf_then_the_environment() {
        let d = tempfile::tempdir().unwrap();
        put(
            d.path(),
            "/etc/X11/xorg.conf.d/00-keyboard.conf",
            "Section \"InputClass\"\n    Option \"XkbLayout\" \"de\"\nEndSection\n",
        );
        let l = Locale {
            sys: sys(
                d.path(),
                &[("LANG", "en_US.UTF-8"), ("LC_TIME", "en_GB.UTF-8")],
            ),
        };
        assert_eq!(
            l.locale_value(),
            ["LANG=en_US.UTF-8", "LC_TIME=en_GB.UTF-8"]
        );
        assert_eq!(l.x11("XKBLAYOUT", "XkbLayout"), "de");
        put(d.path(), "/etc/locale.conf", "LANG=de_DE.UTF-8\n");
        assert_eq!(l.locale_value(), ["LANG=de_DE.UTF-8"]);
        l.set_vconsole(&[("XKBLAYOUT", "us"), ("XKBVARIANT", "")])
            .unwrap();
        assert_eq!(l.x11("XKBLAYOUT", "XkbLayout"), "us");
    }

    /// The services on a private bus, through the tools people use.
    #[test]
    fn tools_see_the_services_on_a_bus() {
        // supervise's tests reap any child (waitpid(-1)); hold their lock so busctl's exit is ours.
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let have = |p: &str| {
            std::process::Command::new(p)
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
        };
        if !have("dbus-daemon") || !have("busctl") {
            eprintln!("skipped: no dbus-daemon or busctl");
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("bus");
        let conf = d.path().join("bus.conf");
        fs::write(
            &conf,
            format!(
                "<busconfig><type>system</type><listen>unix:path={}</listen>\
                 <policy context=\"default\"><allow user=\"*\"/><allow own=\"*\"/>\
                 <allow send_destination=\"*\"/><allow receive_sender=\"*\"/></policy></busconfig>",
                sock.display()
            ),
        )
        .unwrap();
        let mut bus = std::process::Command::new("dbus-daemon")
            .arg(format!("--config-file={}", conf.display()))
            .arg("--nofork")
            .spawn()
            .unwrap();
        let address = format!("unix:path={}", sock.display());
        for _ in 0..100 {
            if sock.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let root = d.path().join("root");
        put(&root, "/etc/hostname", "tab\n");
        put(&root, "/etc/locale.conf", "LANG=en_US.UTF-8\n");
        let (_conn, got) = serve(&address, sys(&root, &[("TZ", "America/Denver")])).unwrap();
        assert_eq!(got, [HOSTNAME1, TIMEDATE1, LOCALE1]);
        let busctl = |args: &[&str]| {
            let o = std::process::Command::new("busctl")
                .arg(format!("--address={address}"))
                .args(args)
                .output()
                .unwrap();
            (
                o.status.success(),
                String::from_utf8_lossy(&o.stdout).trim().to_string(),
            )
        };
        for (name, path) in [
            (HOSTNAME1, HOSTNAME1_PATH),
            (TIMEDATE1, TIMEDATE1_PATH),
            (LOCALE1, LOCALE1_PATH),
        ] {
            let (ok, output) = busctl(&[
                "call",
                name,
                path,
                "org.freedesktop.DBus.Properties",
                "GetAll",
                "s",
                "",
            ]);
            assert!(ok, "Properties.GetAll(\"\") failed for {name}: {output}");
        }
        let get = |name: &str, path: &str, prop: &str| {
            busctl(&["get-property", name, path, name, prop]).1
        };
        assert_eq!(
            get(HOSTNAME1, HOSTNAME1_PATH, "StaticHostname"),
            "s \"tab\""
        );
        assert_eq!(
            get(TIMEDATE1, TIMEDATE1_PATH, "Timezone"),
            "s \"America/Denver\""
        );
        assert_eq!(get(TIMEDATE1, TIMEDATE1_PATH, "NTPSynchronized"), "b true");
        assert_eq!(
            get(LOCALE1, LOCALE1_PATH, "Locale"),
            "as 1 \"LANG=en_US.UTF-8\""
        );
        let (ok, _) = busctl(&[
            "call",
            HOSTNAME1,
            HOSTNAME1_PATH,
            HOSTNAME1,
            "SetPrettyHostname",
            "sb",
            "Galaxy Tab",
            "false",
        ]);
        assert!(ok);
        assert_eq!(
            get(HOSTNAME1, HOSTNAME1_PATH, "PrettyHostname"),
            "s \"Galaxy Tab\""
        );
        let (ok, _) = busctl(&[
            "call",
            TIMEDATE1,
            TIMEDATE1_PATH,
            TIMEDATE1,
            "SetTimezone",
            "sb",
            "Europe/Berlin",
            "false",
        ]);
        assert!(!ok, "Android owns the zone");
        let (ok, _) = busctl(&[
            "call",
            LOCALE1,
            LOCALE1_PATH,
            LOCALE1,
            "SetLocale",
            "asb",
            "1",
            "LANG=de_DE.UTF-8",
            "false",
        ]);
        assert!(ok);
        assert_eq!(
            fs::read_to_string(root.join("etc/locale.conf")).unwrap(),
            "LANG=de_DE.UTF-8\n"
        );
        let _ = bus.kill();
        let _ = bus.wait();
    }
}
