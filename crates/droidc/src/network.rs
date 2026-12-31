//! A stand-in for NetworkManager's connectivity on the container's system bus, fed with Android's
//! network state.
//!
//! Android owns the device's networks; the guest only borrows its connection. Without NetworkManager,
//! GLib's network monitor (`GNetworkMonitor`, which apps, Flatpak and the NetworkMonitor portal use)
//! falls back to reading routes, so it can't tell a captive portal or a network without internet from
//! a working one, and never says a connection is metered. `droidc host-link` serves the
//! `org.freedesktop.NetworkManager` manager object with the properties that monitor reads
//! (`Connectivity`, `Metered`, `State`, `NetworkingEnabled`, `PrimaryConnectionType`), and the host's
//! `network` lines (`ConnectivityManager`'s default network) update it. So an app that waits for a
//! connection, or a store that holds updates on a metered one, follows Android.
//!
//! libnm (gnome-shell's network menu, `nmcli`, GNOME Settings, GNOME Software) loads NetworkManager
//! through `org.freedesktop.DBus.ObjectManager` on `/org/freedesktop`, so that is served too, with
//! the manager, `Settings` and, while Android has a default network, one read-only device, active
//! connection and profile standing for it: Wi-Fi, Ethernet, mobile data (a modem), Bluetooth, or a
//! generic device for a VPN or an unknown transport. The profile is there because NetworkManager never
//! has an active connection without one: GNOME Shell throws and Plasma Mobile's shell crashes on it. On Wi-Fi, when the host gives the network's name (its
//! `wifi/ssid` file, once the person allowed it), that network is the device's one access point and
//! the connection carries its name. The other networks the host's last scan heard (its `wifi/nearby`
//! file, allowed with the name) are listed as access points too, as they were when the device was
//! served: a menu shows them, and joining one is refused like every change. The device takes the interface name the host gives, as the
//! guest shares Android's network namespace. Nothing is configurable: no other network is saved, there
//! are no scans, and requests to change anything are refused, since the networks stay Android's, in
//! its Quick Settings. A real NetworkManager that owns the name is left in charge.

use crate::error::{Error, Result};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

pub const NAME: &str = "org.freedesktop.NetworkManager";
pub const PATH: &str = "/org/freedesktop/NetworkManager";
/// Where libnm asks for the object tree.
pub const ROOT: &str = "/org/freedesktop";
pub const SETTINGS_PATH: &str = "/org/freedesktop/NetworkManager/Settings";

/// Android's default network, as the host reads it from `ConnectivityManager`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Network {
    /// There is a default network.
    pub connected: Option<bool>,
    /// It reaches the internet (`NET_CAPABILITY_VALIDATED`).
    pub validated: Option<bool>,
    /// It sits behind a sign-in page (`NET_CAPABILITY_CAPTIVE_PORTAL`).
    pub portal: Option<bool>,
    /// It is metered (no `NET_CAPABILITY_NOT_METERED`).
    pub metered: Option<bool>,
    /// `wifi`, `cellular`, `ethernet`, `bluetooth` or `vpn`.
    pub transport: Option<String>,
    /// Its interface (`LinkProperties.getInterfaceName()`), such as `wlan0`.
    pub interface: Option<String>,
    /// The Wi-Fi network's name, where the host gives one. Without, [`Server::set`] looks in the
    /// host's `wifi/ssid` file, which only holds a name once the person allowed it.
    #[serde(default)]
    pub ssid: Option<String>,
}

/// Where the host's Wi-Fi files are in the guest.
pub const WIFI_FILES: &str = "/run/android/wifi";

/// A network name NetworkManager could carry: 1 to 32 bytes, and not the host's "unknown".
fn valid_ssid(s: &str) -> bool {
    !s.is_empty() && s.len() <= 32 && s != "unknown"
}

/// The name in the host's `ssid` file under `dir`, if it holds one.
#[must_use]
pub fn ssid_in(dir: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("ssid")).ok()?;
    let name = text.trim_end_matches('\n');
    valid_ssid(name).then(|| name.to_string())
}

/// A network the host's last scan heard (its `wifi/nearby` file): listed, never joined from here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nearby {
    pub ssid: String,
    /// NetworkManager's 0 to 100.
    pub strength: u8,
    /// It asks for a password.
    pub secured: bool,
}

/// The most networks listed beside the one Android is on.
const NEARBY_MOST: usize = 30;

/// The networks in the host's `nearby` text: a line each as `strength 0-4`, `open` or `secured`,
/// and the name, with tabs between. Lines that aren't that are skipped.
#[must_use]
pub fn parse_nearby(text: &str) -> Vec<Nearby> {
    text.lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            let level = parts.next()?.parse::<u8>().ok().filter(|l| *l <= 4)?;
            let secured = match parts.next()? {
                "secured" => true,
                "open" => false,
                _ => return None,
            };
            let ssid = parts.next().filter(|s| valid_ssid(s))?;
            Some(Nearby {
                ssid: ssid.to_string(),
                strength: level * 25,
                secured,
            })
        })
        .take(NEARBY_MOST)
        .collect()
}

/// The networks in the host's `nearby` file under `dir`; none where it isn't there or can't be read
/// (the person didn't allow it).
#[must_use]
pub fn nearby_in(dir: &std::path::Path) -> Vec<Nearby> {
    std::fs::read_to_string(dir.join("nearby")).map_or_else(|_| Vec::new(), |t| parse_nearby(&t))
}

/// Signal as NetworkManager's 0 to 100, from the host's `signal` file (dBm) under `dir`; 0 unknown.
#[must_use]
pub fn strength_in(dir: &std::path::Path) -> u8 {
    std::fs::read_to_string(dir.join("signal"))
        .ok()
        .and_then(|t| t.trim().parse::<i32>().ok())
        .map_or(0, |dbm| (2 * (dbm + 100)).clamp(0, 100) as u8)
}

// NetworkManager's enums (nm-dbus-interface.h).
const STATE_DISCONNECTED: u32 = 20;
const STATE_CONNECTED_SITE: u32 = 60;
const STATE_CONNECTED_GLOBAL: u32 = 70;
const CONNECTIVITY_NONE: u32 = 1;
const CONNECTIVITY_PORTAL: u32 = 2;
const CONNECTIVITY_LIMITED: u32 = 3;
const CONNECTIVITY_FULL: u32 = 4;
const METERED_UNKNOWN: u32 = 0;
const METERED_YES: u32 = 1;
const METERED_NO: u32 = 2;

// Device types, device and active-connection states (nm-dbus-interface.h).
const DEVICE_TYPE_ETHERNET: u32 = 1;
const DEVICE_TYPE_WIFI: u32 = 2;
const DEVICE_TYPE_BT: u32 = 5;
const DEVICE_TYPE_MODEM: u32 = 8;
const DEVICE_TYPE_GENERIC: u32 = 14;
const DEVICE_STATE_ACTIVATED: u32 = 100;
const DEVICE_STATE_REASON_NONE: u32 = 0;
const ACTIVE_STATE_ACTIVATED: u32 = 2;
// Layer 2, IPv4 and IPv6 ready.
const ACTIVATION_FLAGS_READY: u32 = 0x4 | 0x8 | 0x10;
const VPN_STATE_ACTIVATED: u32 = 5;
const WIFI_MODE_INFRA: u32 = 2;
// NM_WIFI_DEVICE_CAP_: TKIP, CCMP, WPA and RSN, which every Android device has. Clients take a secured
// network for one the device can't use without them.
const WIFI_CAPABILITIES: u32 = 0x4 | 0x8 | 0x10 | 0x20;
const BT_CAPABILITY_NAP: u32 = 2;
const MODEM_CAPABILITY_GSM_UMTS: u32 = 0x4;
const MODEM_CAPABILITY_LTE: u32 = 0x8;

/// The kind of device that stands for Android's default network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Wifi,
    Ethernet,
    Modem,
    Bluetooth,
    /// A VPN, or a transport the host didn't name.
    Generic,
}

impl Kind {
    fn of(transport: Option<&str>) -> Kind {
        match transport {
            Some("wifi") => Kind::Wifi,
            Some("ethernet") => Kind::Ethernet,
            Some("cellular") => Kind::Modem,
            Some("bluetooth") => Kind::Bluetooth,
            _ => Kind::Generic,
        }
    }

    fn device_type(self) -> u32 {
        match self {
            Kind::Wifi => DEVICE_TYPE_WIFI,
            Kind::Ethernet => DEVICE_TYPE_ETHERNET,
            Kind::Modem => DEVICE_TYPE_MODEM,
            Kind::Bluetooth => DEVICE_TYPE_BT,
            Kind::Generic => DEVICE_TYPE_GENERIC,
        }
    }

    /// The connection type (a setting name), as `PrimaryConnectionType` and `Type` give it.
    fn connection_type(self, vpn: bool) -> &'static str {
        match self {
            _ if vpn => "vpn",
            Kind::Wifi => "802-11-wireless",
            Kind::Ethernet => "802-3-ethernet",
            Kind::Modem => "gsm",
            Kind::Bluetooth => "bluetooth",
            Kind::Generic => "generic",
        }
    }

    /// The interface name when the host gives none: Android's usual one for the transport.
    fn default_interface(self, vpn: bool) -> &'static str {
        match self {
            _ if vpn => "tun0",
            Kind::Wifi => "wlan0",
            Kind::Ethernet => "eth0",
            Kind::Modem => "rmnet_data0",
            Kind::Bluetooth => "bt-pan",
            Kind::Generic => "android0",
        }
    }

    /// The active connection's name, as the network menu and `nmcli` show it.
    fn label(self, vpn: bool) -> &'static str {
        match self {
            _ if vpn => "Android VPN",
            Kind::Wifi => "Android Wi-Fi",
            Kind::Ethernet => "Android Ethernet",
            Kind::Modem => "Android mobile data",
            Kind::Bluetooth => "Android Bluetooth tethering",
            Kind::Generic => "Android network",
        }
    }

    /// A fixed UUID per kind, so the connection keeps its identity across a reconnect.
    fn uuid(self, vpn: bool) -> &'static str {
        match self {
            _ if vpn => "6b2f1c3e-0d5a-4f0e-9a51-d401dc000005",
            Kind::Wifi => "6b2f1c3e-0d5a-4f0e-9a51-d401dc000001",
            Kind::Ethernet => "6b2f1c3e-0d5a-4f0e-9a51-d401dc000002",
            Kind::Modem => "6b2f1c3e-0d5a-4f0e-9a51-d401dc000003",
            Kind::Bluetooth => "6b2f1c3e-0d5a-4f0e-9a51-d401dc000004",
            Kind::Generic => "6b2f1c3e-0d5a-4f0e-9a51-d401dc000006",
        }
    }
}

/// The device and active connection that stand for Android's default network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub kind: Kind,
    pub vpn: bool,
    pub interface: String,
    /// The Wi-Fi network's name, when the host gave one: served as the one access point.
    pub ssid: Option<String>,
}

/// The settings of a profile, by section, as NetworkManager's D-Bus API gives them.
pub type Sections = HashMap<String, HashMap<String, OwnedValue>>;

/// The address Android gives for a radio whose own it hides from apps.
const HIDDEN_ADDRESS: [u8; 6] = [0x02, 0, 0, 0, 0, 0];

impl Link {
    /// The connection's name: the Wi-Fi network's when known.
    fn id(&self) -> &str {
        self.ssid
            .as_deref()
            .unwrap_or_else(|| self.kind.label(self.vpn))
    }

    fn uuid(&self) -> &'static str {
        self.kind.uuid(self.vpn)
    }

    fn connection_type(&self) -> &'static str {
        self.kind.connection_type(self.vpn)
    }

    /// The profile behind the connection. Each kind has what NetworkManager requires of it, since
    /// clients read those without checking. `secured`: the Wi-Fi network asks for a password.
    fn settings(&self, secured: bool) -> Sections {
        fn section<const N: usize>(entries: [(&str, Value<'_>); N]) -> HashMap<String, OwnedValue> {
            entries
                .into_iter()
                .map(|(k, v)| {
                    (
                        k.to_string(),
                        v.try_to_owned().expect("no file descriptors"),
                    )
                })
                .collect()
        }
        let mut connection = section([
            ("id", self.id().into()),
            ("uuid", self.uuid().into()),
            ("type", self.connection_type().into()),
            ("read-only", true.into()),
        ]);
        let own = match self.kind {
            _ if self.vpn => section([
                ("service-type", "dev.droidc.android".into()),
                ("data", HashMap::<String, String>::new().into()),
            ]),
            Kind::Wifi => {
                // A profile always names its network (GNOME Settings crashes on one that doesn't), so
                // one whose name Android keeps to itself goes by the connection's.
                let mut wireless = section([
                    ("ssid", self.id().as_bytes().to_vec().into()),
                    ("mode", "infrastructure".into()),
                ]);
                if secured {
                    wireless.extend(section([("security", "802-11-wireless-security".into())]));
                }
                wireless
            }
            Kind::Bluetooth => section([
                ("bdaddr", HIDDEN_ADDRESS.to_vec().into()),
                ("type", "panu".into()),
            ]),
            Kind::Generic => {
                connection.extend(section([(
                    "interface-name",
                    self.interface.as_str().into(),
                )]));
                section([])
            }
            Kind::Ethernet | Kind::Modem => section([]),
        };
        let mut all = Sections::from([
            ("connection".into(), connection),
            (self.connection_type().into(), own),
            ("ipv4".into(), section([("method", "auto".into())])),
            ("ipv6".into(), section([("method", "auto".into())])),
        ]);
        if secured {
            all.insert(
                "802-11-wireless-security".into(),
                section([
                    // As the access point's flags say. NM_SETTING_SECRET_FLAG_NOT_SAVED: the
                    // password is Android's.
                    ("key-mgmt", "wpa-psk".into()),
                    ("psk-flags", 2u32.into()),
                ]),
            );
        }
        all
    }
}

/// What the manager reports for a [`Network`].
#[derive(Debug, Clone, PartialEq)]
pub struct ManagerState {
    pub state: u32,
    pub connectivity: u32,
    pub metered: u32,
    pub primary_type: String,
    /// The device served while there is a default network.
    pub link: Option<Link>,
}

impl Default for ManagerState {
    /// Before the host's first line: connected, as the route-reading monitor would say, but with no
    /// device to show.
    fn default() -> Self {
        ManagerState {
            state: STATE_CONNECTED_GLOBAL,
            connectivity: CONNECTIVITY_FULL,
            metered: METERED_UNKNOWN,
            primary_type: String::new(),
            link: None,
        }
    }
}

impl ManagerState {
    pub fn from_network(n: &Network) -> ManagerState {
        let connected = n.connected.unwrap_or(true);
        let (state, connectivity) = if !connected {
            (STATE_DISCONNECTED, CONNECTIVITY_NONE)
        } else if n.portal == Some(true) {
            (STATE_CONNECTED_SITE, CONNECTIVITY_PORTAL)
        } else if n.validated == Some(false) {
            (STATE_CONNECTED_SITE, CONNECTIVITY_LIMITED)
        } else {
            (STATE_CONNECTED_GLOBAL, CONNECTIVITY_FULL)
        };
        let metered = match n.metered {
            _ if !connected => METERED_UNKNOWN,
            Some(true) => METERED_YES,
            Some(false) => METERED_NO,
            None => METERED_UNKNOWN,
        };
        let link = connected.then(|| {
            let vpn = n.transport.as_deref() == Some("vpn");
            let kind = Kind::of(n.transport.as_deref());
            let interface = n
                .interface
                .as_deref()
                .filter(|i| valid_interface(i))
                .unwrap_or(kind.default_interface(vpn))
                .to_string();
            let ssid = n
                .ssid
                .as_deref()
                .filter(|s| kind == Kind::Wifi && !vpn && valid_ssid(s))
                .map(str::to_string);
            Link {
                kind,
                vpn,
                interface,
                ssid,
            }
        });
        let primary_type = match (&link, n.transport.as_deref()) {
            (Some(l), Some(_)) => l.kind.connection_type(l.vpn),
            _ => "",
        }
        .to_string();
        ManagerState {
            state,
            connectivity,
            metered,
            primary_type,
            link,
        }
    }
}

/// A Linux interface name: 1 to 15 bytes, no `/`, whitespace or NUL.
fn valid_interface(name: &str) -> bool {
    (1..16).contains(&name.len())
        && name != "."
        && name != ".."
        && !name
            .bytes()
            .any(|b| b == b'/' || b == 0 || b.is_ascii_whitespace())
}

#[derive(Default)]
struct Inner {
    state: ManagerState,
    /// Bumped each time a new device is served, so a device's path is never reused for another.
    generation: u32,
    /// How many nearby access points the current device was served with (see [`nearby_path`]).
    nearby: usize,
    /// The profiles listed, by generation and UUID: the current network's, and for a moment the last
    /// one's.
    profiles: Vec<(u32, &'static str)>,
    /// The device names its active connection: only once it has been announced without. NetworkManager's
    /// devices are there before they are used, and GNOME Shell throws on a new modem already in use.
    in_use: bool,
    /// When a client last read a profile's settings.
    profile_read: Option<Instant>,
}

/// How long clients get to read a new profile: until none has for the first of these, or the second.
const PROFILE_QUIET: Duration = Duration::from_millis(30);
const PROFILE_LONGEST: Duration = Duration::from_millis(250);

type Shared = Arc<Mutex<Inner>>;

fn lock(s: &Shared) -> std::sync::MutexGuard<'_, Inner> {
    s.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn read(s: &Shared) -> ManagerState {
    lock(s).state.clone()
}

fn no_path() -> OwnedObjectPath {
    OwnedObjectPath::try_from("/").unwrap()
}

fn device_path(generation: u32) -> OwnedObjectPath {
    OwnedObjectPath::try_from(format!("{PATH}/Devices/{generation}")).unwrap()
}

fn ap_path(generation: u32) -> OwnedObjectPath {
    OwnedObjectPath::try_from(format!("{PATH}/AccessPoint/{generation}")).unwrap()
}

fn nearby_path(generation: u32, i: usize) -> OwnedObjectPath {
    OwnedObjectPath::try_from(format!("{PATH}/AccessPoint/{generation}_{i}")).unwrap()
}

fn active_path(generation: u32) -> OwnedObjectPath {
    OwnedObjectPath::try_from(format!("{PATH}/ActiveConnection/{generation}")).unwrap()
}

fn profile_path(generation: u32) -> OwnedObjectPath {
    OwnedObjectPath::try_from(format!("{SETTINGS_PATH}/{generation}")).unwrap()
}

/// The served device's path, if there is one.
fn current_device(s: &Shared) -> Option<OwnedObjectPath> {
    let i = lock(s);
    i.state.link.as_ref().map(|_| device_path(i.generation))
}

fn current_active(s: &Shared) -> Option<OwnedObjectPath> {
    let i = lock(s);
    i.state.link.as_ref().map(|_| active_path(i.generation))
}

fn refused() -> zbus::fdo::Error {
    zbus::fdo::Error::NotSupported(
        "networks are Android's: change them in its Quick Settings".into(),
    )
}

struct Manager {
    state: Shared,
}

#[zbus::interface(name = "org.freedesktop.NetworkManager")]
impl Manager {
    fn get_devices(&self) -> Vec<OwnedObjectPath> {
        current_device(&self.state).into_iter().collect()
    }

    fn get_all_devices(&self) -> Vec<OwnedObjectPath> {
        current_device(&self.state).into_iter().collect()
    }

    fn get_device_by_ip_iface(&self, iface: &str) -> zbus::fdo::Result<OwnedObjectPath> {
        let i = lock(&self.state);
        match &i.state.link {
            Some(l) if l.interface == iface => Ok(device_path(i.generation)),
            _ => Err(zbus::fdo::Error::UnknownObject(format!(
                "no device {iface}"
            ))),
        }
    }

    fn get_permissions(&self) -> std::collections::HashMap<String, String> {
        Default::default()
    }

    /// Android checks connectivity itself; this reports what it last said.
    fn check_connectivity(&self) -> u32 {
        read(&self.state).connectivity
    }

    fn activate_connection(
        &self,
        _connection: OwnedObjectPath,
        _device: OwnedObjectPath,
        _specific: OwnedObjectPath,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        Err(refused())
    }

    fn deactivate_connection(&self, _active: OwnedObjectPath) -> zbus::fdo::Result<()> {
        Err(refused())
    }

    fn enable(&self, _enable: bool) -> zbus::fdo::Result<()> {
        Err(refused())
    }

    #[zbus(name = "state")]
    fn get_state(&self) -> u32 {
        read(&self.state).state
    }

    /// NetworkManager's own `StateChanged` signal, besides the property's.
    #[zbus(signal, name = "StateChanged")]
    async fn state_signal(
        e: &zbus::object_server::SignalEmitter<'_>,
        state: u32,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn device_added(
        e: &zbus::object_server::SignalEmitter<'_>,
        device: zbus::zvariant::ObjectPath<'_>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn device_removed(
        e: &zbus::object_server::SignalEmitter<'_>,
        device: zbus::zvariant::ObjectPath<'_>,
    ) -> zbus::Result<()>;

    #[zbus(property)]
    fn devices(&self) -> Vec<OwnedObjectPath> {
        self.get_devices()
    }

    #[zbus(property)]
    fn all_devices(&self) -> Vec<OwnedObjectPath> {
        self.get_all_devices()
    }

    #[zbus(property)]
    fn checkpoints(&self) -> Vec<OwnedObjectPath> {
        Vec::new()
    }

    #[zbus(property)]
    fn active_connections(&self) -> Vec<OwnedObjectPath> {
        current_active(&self.state).into_iter().collect()
    }

    #[zbus(property)]
    fn primary_connection(&self) -> OwnedObjectPath {
        current_active(&self.state).unwrap_or_else(no_path)
    }

    #[zbus(property)]
    fn activating_connection(&self) -> OwnedObjectPath {
        no_path()
    }

    #[zbus(property)]
    fn primary_connection_type(&self) -> String {
        read(&self.state).primary_type
    }

    #[zbus(property)]
    fn metered(&self) -> u32 {
        read(&self.state).metered
    }

    #[zbus(property)]
    fn networking_enabled(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn wireless_enabled(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn wireless_hardware_enabled(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn wwan_enabled(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn wwan_hardware_enabled(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn startup(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn version(&self) -> String {
        format!("droidc-{}", crate::VERSION)
    }

    #[zbus(property)]
    fn state(&self) -> u32 {
        read(&self.state).state
    }

    #[zbus(property)]
    fn connectivity(&self) -> u32 {
        read(&self.state).connectivity
    }

    #[zbus(property)]
    fn connectivity_check_available(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn connectivity_check_enabled(&self) -> bool {
        true
    }
}

/// The profiles: only the current network's, and none can be added.
struct Settings {
    state: Shared,
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.Settings")]
impl Settings {
    fn list_connections(&self) -> Vec<OwnedObjectPath> {
        let i = lock(&self.state);
        i.profiles.iter().map(|(g, _)| profile_path(*g)).collect()
    }

    fn get_connection_by_uuid(&self, uuid: &str) -> zbus::fdo::Result<OwnedObjectPath> {
        let i = lock(&self.state);
        let found = i.profiles.iter().rfind(|(_, u)| *u == uuid);
        found
            .map(|(g, _)| profile_path(*g))
            .ok_or_else(|| zbus::fdo::Error::UnknownObject(format!("no connection {uuid}")))
    }

    #[zbus(signal)]
    async fn new_connection(
        e: &zbus::object_server::SignalEmitter<'_>,
        connection: zbus::zvariant::ObjectPath<'_>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn connection_removed(
        e: &zbus::object_server::SignalEmitter<'_>,
        connection: zbus::zvariant::ObjectPath<'_>,
    ) -> zbus::Result<()>;

    fn add_connection(&self, _settings: Sections) -> zbus::fdo::Result<OwnedObjectPath> {
        Err(refused())
    }

    fn add_connection_unsaved(&self, _settings: Sections) -> zbus::fdo::Result<OwnedObjectPath> {
        Err(refused())
    }

    fn reload_connections(&self) -> bool {
        false
    }

    fn save_hostname(&self, _hostname: &str) -> zbus::fdo::Result<()> {
        Err(refused())
    }

    #[zbus(property)]
    fn connections(&self) -> Vec<OwnedObjectPath> {
        self.list_connections()
    }

    #[zbus(property)]
    fn hostname(&self) -> String {
        std::fs::read_to_string("/proc/sys/kernel/hostname")
            .map(|h| h.trim().to_string())
            .unwrap_or_default()
    }

    #[zbus(property)]
    fn can_modify(&self) -> bool {
        false
    }
}

/// The profile of Android's default network: what it is on, to read only.
struct Profile {
    link: Link,
    secured: bool,
    state: Shared,
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.Settings.Connection")]
impl Profile {
    fn get_settings(&self) -> Sections {
        lock(&self.state).profile_read = Some(Instant::now());
        self.link.settings(self.secured)
    }

    fn get_secrets(&self, _section: &str) -> zbus::fdo::Result<Sections> {
        Err(zbus::fdo::Error::AccessDenied(
            "Android keeps the password of its networks to itself".into(),
        ))
    }

    fn update(&self, _settings: Sections) -> zbus::fdo::Result<()> {
        Err(refused())
    }

    fn update_unsaved(&self, _settings: Sections) -> zbus::fdo::Result<()> {
        Err(refused())
    }

    #[zbus(name = "Update2")]
    fn update2(
        &self,
        _settings: Sections,
        _flags: u32,
        _args: HashMap<String, OwnedValue>,
    ) -> zbus::fdo::Result<HashMap<String, OwnedValue>> {
        Err(refused())
    }

    fn delete(&self) -> zbus::fdo::Result<()> {
        Err(refused())
    }

    fn clear_secrets(&self) -> zbus::fdo::Result<()> {
        Err(refused())
    }

    fn save(&self) -> zbus::fdo::Result<()> {
        Err(refused())
    }

    #[zbus(signal)]
    async fn removed(e: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(property)]
    fn unsaved(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn flags(&self) -> u32 {
        0
    }

    /// Not kept in a file.
    #[zbus(property)]
    fn filename(&self) -> String {
        String::new()
    }
}

/// The device for Android's default network: read-only, always activated while it is served.
struct Device {
    link: Link,
    active: OwnedObjectPath,
    profile: OwnedObjectPath,
    state: Shared,
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.Device")]
impl Device {
    fn disconnect(&self) -> zbus::fdo::Result<()> {
        Err(refused())
    }

    fn delete(&self) -> zbus::fdo::Result<()> {
        Err(refused())
    }

    #[zbus(property)]
    fn udi(&self) -> String {
        format!("/sys/class/net/{}", self.link.interface)
    }

    #[zbus(property)]
    fn path(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn interface(&self) -> String {
        self.link.interface.clone()
    }

    #[zbus(property)]
    fn ip_interface(&self) -> String {
        self.link.interface.clone()
    }

    #[zbus(property)]
    fn driver(&self) -> String {
        "android".into()
    }

    #[zbus(property)]
    fn driver_version(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn firmware_version(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn capabilities(&self) -> u32 {
        0
    }

    #[zbus(property)]
    fn state(&self) -> u32 {
        DEVICE_STATE_ACTIVATED
    }

    #[zbus(property)]
    fn state_reason(&self) -> (u32, u32) {
        (DEVICE_STATE_ACTIVATED, DEVICE_STATE_REASON_NONE)
    }

    #[zbus(property)]
    fn active_connection(&self) -> OwnedObjectPath {
        if lock(&self.state).in_use {
            self.active.clone()
        } else {
            no_path()
        }
    }

    #[zbus(property)]
    fn ip4_config(&self) -> OwnedObjectPath {
        no_path()
    }

    #[zbus(property)]
    fn dhcp4_config(&self) -> OwnedObjectPath {
        no_path()
    }

    #[zbus(property)]
    fn ip6_config(&self) -> OwnedObjectPath {
        no_path()
    }

    #[zbus(property)]
    fn dhcp6_config(&self) -> OwnedObjectPath {
        no_path()
    }

    /// Android manages it; `nmcli` shows the device as unmanaged otherwise.
    #[zbus(property)]
    fn managed(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn autoconnect(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn firmware_missing(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn nm_plugin_missing(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn device_type(&self) -> u32 {
        self.link.kind.device_type()
    }

    #[zbus(property)]
    fn available_connections(&self) -> Vec<OwnedObjectPath> {
        vec![self.profile.clone()]
    }

    #[zbus(property)]
    fn physical_port_id(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn mtu(&self) -> u32 {
        0
    }

    #[zbus(property)]
    fn metered(&self) -> u32 {
        read(&self.state).metered
    }

    #[zbus(property)]
    fn real(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn ip4_connectivity(&self) -> u32 {
        read(&self.state).connectivity
    }

    #[zbus(property)]
    fn ip6_connectivity(&self) -> u32 {
        read(&self.state).connectivity
    }

    #[zbus(property)]
    fn interface_flags(&self) -> u32 {
        // NM_DEVICE_INTERFACE_FLAG_UP | LOWER_UP | CARRIER
        0x1 | 0x2 | 0x10000
    }

    #[zbus(property)]
    fn hw_address(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn ports(&self) -> Vec<OwnedObjectPath> {
        Vec::new()
    }
}

/// Wi-Fi: no scans, as Android owns the radio. The access points are the network Android is on,
/// when the host gave its name, and the others its last scan heard, as they were when the device
/// was served.
struct Wireless {
    ap: Option<OwnedObjectPath>,
    others: Vec<OwnedObjectPath>,
}

impl Wireless {
    fn all(&self) -> Vec<OwnedObjectPath> {
        self.ap.iter().chain(&self.others).cloned().collect()
    }
}

/// A network: the one Android is on (`strength` is then read from the host's file each time) or
/// one heard nearby. Only its name, signal and whether it asks for a password are known.
struct AccessPoint {
    ssid: String,
    strength: Option<u8>,
    secured: bool,
}

// nm-dbus-interface.h: NM_802_11_AP_FLAGS_PRIVACY, and pairwise CCMP with PSK key management.
const AP_FLAGS_PRIVACY: u32 = 0x1;
const AP_SEC_CCMP_PSK: u32 = 0x8 | 0x80 | 0x100;

#[zbus::interface(name = "org.freedesktop.NetworkManager.AccessPoint")]
impl AccessPoint {
    #[zbus(property)]
    fn flags(&self) -> u32 {
        if self.secured {
            AP_FLAGS_PRIVACY
        } else {
            0
        }
    }
    #[zbus(property)]
    fn wpa_flags(&self) -> u32 {
        0
    }
    /// The host only says "secured": shown as the usual kind, so a menu draws its lock.
    #[zbus(property)]
    fn rsn_flags(&self) -> u32 {
        if self.secured {
            AP_SEC_CCMP_PSK
        } else {
            0
        }
    }
    #[zbus(property)]
    fn ssid(&self) -> Vec<u8> {
        self.ssid.as_bytes().to_vec()
    }
    #[zbus(property)]
    fn frequency(&self) -> u32 {
        0
    }
    /// Hidden, but not left out: libnm matches no profile with an access point that has none.
    #[zbus(property)]
    fn hw_address(&self) -> String {
        HIDDEN_ADDRESS.map(|b| format!("{b:02X}")).join(":")
    }
    #[zbus(property)]
    fn mode(&self) -> u32 {
        WIFI_MODE_INFRA
    }
    #[zbus(property)]
    fn max_bitrate(&self) -> u32 {
        0
    }
    /// Read from the host's file when asked; no change signal follows it.
    #[zbus(property)]
    fn strength(&self) -> u8 {
        self.strength
            .unwrap_or_else(|| strength_in(std::path::Path::new(WIFI_FILES)))
    }
    #[zbus(property)]
    fn last_seen(&self) -> i32 {
        -1
    }
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.Device.Wireless")]
impl Wireless {
    fn get_access_points(&self) -> Vec<OwnedObjectPath> {
        self.all()
    }

    fn get_all_access_points(&self) -> Vec<OwnedObjectPath> {
        self.all()
    }

    fn request_scan(
        &self,
        _options: std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
    ) -> zbus::fdo::Result<()> {
        Err(refused())
    }

    #[zbus(property)]
    fn hw_address(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn perm_hw_address(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn mode(&self) -> u32 {
        WIFI_MODE_INFRA
    }

    #[zbus(property)]
    fn bitrate(&self) -> u32 {
        0
    }

    #[zbus(property)]
    fn access_points(&self) -> Vec<OwnedObjectPath> {
        self.all()
    }

    #[zbus(property)]
    fn active_access_point(&self) -> OwnedObjectPath {
        self.ap.clone().unwrap_or_else(no_path)
    }

    #[zbus(property)]
    fn wireless_capabilities(&self) -> u32 {
        WIFI_CAPABILITIES
    }

    #[zbus(property)]
    fn last_scan(&self) -> i64 {
        -1
    }
}

struct Wired;

#[zbus::interface(name = "org.freedesktop.NetworkManager.Device.Wired")]
impl Wired {
    #[zbus(property)]
    fn hw_address(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn perm_hw_address(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn speed(&self) -> u32 {
        0
    }

    #[zbus(property)]
    fn s390_subchannels(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(property)]
    fn carrier(&self) -> bool {
        true
    }
}

struct Modem;

#[zbus::interface(name = "org.freedesktop.NetworkManager.Device.Modem")]
impl Modem {
    #[zbus(property)]
    fn modem_capabilities(&self) -> u32 {
        MODEM_CAPABILITY_GSM_UMTS | MODEM_CAPABILITY_LTE
    }

    #[zbus(property)]
    fn current_capabilities(&self) -> u32 {
        MODEM_CAPABILITY_GSM_UMTS | MODEM_CAPABILITY_LTE
    }

    #[zbus(property)]
    fn device_id(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn operator_code(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn apn(&self) -> String {
        String::new()
    }
}

struct Bluetooth;

#[zbus::interface(name = "org.freedesktop.NetworkManager.Device.Bluetooth")]
impl Bluetooth {
    #[zbus(property)]
    fn hw_address(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn name(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn bt_capabilities(&self) -> u32 {
        BT_CAPABILITY_NAP
    }
}

struct Generic;

#[zbus::interface(name = "org.freedesktop.NetworkManager.Device.Generic")]
impl Generic {
    #[zbus(property)]
    fn hw_address(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn type_description(&self) -> String {
        "android".into()
    }
}

/// The active connection on the device: always activated and the default route.
struct Active {
    link: Link,
    device: OwnedObjectPath,
    profile: OwnedObjectPath,
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.Connection.Active")]
impl Active {
    #[zbus(property)]
    fn connection(&self) -> OwnedObjectPath {
        self.profile.clone()
    }

    #[zbus(property)]
    fn specific_object(&self) -> OwnedObjectPath {
        no_path()
    }

    #[zbus(property)]
    fn id(&self) -> String {
        self.link.id().into()
    }

    #[zbus(property)]
    fn uuid(&self) -> String {
        self.link.uuid().into()
    }

    #[zbus(property, name = "Type")]
    fn kind(&self) -> String {
        self.link.connection_type().into()
    }

    #[zbus(property)]
    fn devices(&self) -> Vec<OwnedObjectPath> {
        vec![self.device.clone()]
    }

    #[zbus(property)]
    fn state(&self) -> u32 {
        ACTIVE_STATE_ACTIVATED
    }

    #[zbus(property)]
    fn state_flags(&self) -> u32 {
        ACTIVATION_FLAGS_READY
    }

    #[zbus(property)]
    fn default(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn default6(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn ip4_config(&self) -> OwnedObjectPath {
        no_path()
    }

    #[zbus(property)]
    fn dhcp4_config(&self) -> OwnedObjectPath {
        no_path()
    }

    #[zbus(property)]
    fn ip6_config(&self) -> OwnedObjectPath {
        no_path()
    }

    #[zbus(property)]
    fn dhcp6_config(&self) -> OwnedObjectPath {
        no_path()
    }

    #[zbus(property)]
    fn vpn(&self) -> bool {
        self.link.vpn
    }

    #[zbus(property)]
    fn controller(&self) -> OwnedObjectPath {
        no_path()
    }

    #[zbus(property)]
    fn master(&self) -> OwnedObjectPath {
        no_path()
    }
}

/// Beside [`Active`] for a VPN, which clients only take for one, and for connected, with this.
struct Vpn;

#[zbus::interface(name = "org.freedesktop.NetworkManager.VPN.Connection")]
impl Vpn {
    #[zbus(property)]
    fn vpn_state(&self) -> u32 {
        VPN_STATE_ACTIVATED
    }

    #[zbus(property)]
    fn banner(&self) -> String {
        String::new()
    }
}

/// The served manager. Keep it to keep serving.
pub struct Server {
    conn: zbus::blocking::Connection,
    state: Shared,
}

impl Server {
    /// Serves on `conn` (the container's system bus). Fails if a real NetworkManager owns the name.
    pub fn serve(conn: zbus::blocking::Connection) -> Result<Server> {
        let ctx = |e: zbus::Error| Error::internal(format!("system bus: {e}"));
        let state: Shared = Arc::new(Mutex::new(Inner::default()));
        {
            let server = conn.object_server();
            crate::dbus_properties::at(
                &server,
                PATH,
                Manager {
                    state: state.clone(),
                },
            )
            .map_err(ctx)?;
            crate::dbus_properties::at(
                &server,
                SETTINGS_PATH,
                Settings {
                    state: state.clone(),
                },
            )
            .map_err(ctx)?;
            // After the objects, so one InterfacesAdded per object goes out, before the name is ours.
            server.at(ROOT, zbus::fdo::ObjectManager).map_err(ctx)?;
        }
        use zbus::fdo::RequestNameFlags as F;
        match conn.request_name_with_flags(NAME, F::DoNotQueue.into()) {
            Ok(zbus::fdo::RequestNameReply::PrimaryOwner) => {}
            Ok(_) => {
                return Err(Error::new(
                    crate::error::ErrorKind::Locked,
                    format!("{NAME} is owned by another service"),
                ))
            }
            Err(e) => return Err(ctx(e)),
        }
        Ok(Server { conn, state })
    }

    /// Takes the host's network state, announcing what changed. A new or lost default network
    /// replaces the device, active connection and profile; their objects come before the manager and
    /// settings name them, and go after they stop. The profile comes first and goes last, so an active
    /// connection always has one.
    pub fn set(&self, n: &Network) -> Result<()> {
        let mut n = n.clone();
        if n.ssid.is_none() && n.transport.as_deref() == Some("wifi") {
            n.ssid = ssid_in(std::path::Path::new(WIFI_FILES));
        }
        let new = ManagerState::from_network(&n);
        // What the host's last scan heard, for a Wi-Fi device served now.
        let nearby = match &new.link {
            Some(l) if l.kind == Kind::Wifi && !l.vpn => {
                nearby_in(std::path::Path::new(WIFI_FILES))
            }
            _ => Vec::new(),
        };
        let ctx = |e: zbus::Error| Error::internal(format!("system bus: {e}"));
        let server = self.conn.object_server();
        let settings = server
            .interface::<_, Settings>(SETTINGS_PATH)
            .map_err(ctx)?;
        let (known, next_gen) = {
            let i = lock(&self.state);
            if i.state == new {
                return Ok(());
            }
            (new.link == i.state.link, i.generation + 1)
        };
        if let Some(link) = new.link.as_ref().filter(|_| !known) {
            self.add_profile(&settings, next_gen, link, &nearby)
                .map_err(ctx)?;
        }
        let (old, old_gen, new_gen, old_nearby) = {
            let mut i = lock(&self.state);
            let old_gen = i.generation;
            let old_nearby = i.nearby;
            if new.link != i.state.link {
                i.nearby = new
                    .link
                    .as_ref()
                    .map_or(0, |l| others_of(&nearby, l.ssid.as_deref()).count());
            }
            if new.link.is_some() && new.link != i.state.link {
                i.generation += 1;
                i.in_use = false;
            }
            let new_gen = i.generation;
            (
                std::mem::replace(&mut i.state, new.clone()),
                old_gen,
                new_gen,
                old_nearby,
            )
        };
        let relinked = old.link != new.link;
        if relinked {
            if let Some(link) = &new.link {
                add_link(&server, new_gen, link, &self.state, &nearby).map_err(ctx)?;
            }
        }
        let m = server.interface::<_, Manager>(PATH).map_err(ctx)?;
        let (g, e) = (m.get(), m.signal_emitter());
        zbus::block_on(async {
            if relinked {
                if old.link.is_some() {
                    Manager::device_removed(e, device_path(old_gen).as_ref()).await?;
                }
                if new.link.is_some() {
                    Manager::device_added(e, device_path(new_gen).as_ref()).await?;
                }
                g.devices_changed(e).await?;
                g.all_devices_changed(e).await?;
                g.active_connections_changed(e).await?;
                g.primary_connection_changed(e).await?;
            }
            Ok::<_, zbus::Error>(())
        })
        .map_err(ctx)?;
        if relinked && new.link.is_some() {
            let d = server
                .interface::<_, Device>(device_path(new_gen))
                .map_err(ctx)?;
            lock(&self.state).in_use = true;
            zbus::block_on(d.get().active_connection_changed(d.signal_emitter())).map_err(ctx)?;
        }
        zbus::block_on(async {
            if old.state != new.state {
                g.state_changed(e).await?;
                Manager::state_signal(e, new.state).await?;
            }
            if old.connectivity != new.connectivity {
                g.connectivity_changed(e).await?;
            }
            if old.metered != new.metered {
                g.metered_changed(e).await?;
            }
            if old.primary_type != new.primary_type {
                g.primary_connection_type_changed(e).await?;
            }
            Ok::<_, zbus::Error>(())
        })
        .map_err(ctx)?;
        if relinked {
            if let Some(link) = &old.link {
                remove_link(&server, old_gen, link, old_nearby).map_err(ctx)?;
                lock(&self.state).profiles.retain(|(g, _)| *g != old_gen);
                let path = profile_path(old_gen);
                let p = server.interface::<_, Profile>(&path).map_err(ctx)?;
                let (g, e) = (settings.get(), settings.signal_emitter());
                zbus::block_on(async {
                    g.connections_changed(e).await?;
                    Profile::removed(p.signal_emitter()).await?;
                    Settings::connection_removed(e, path.as_ref()).await
                })
                .map_err(ctx)?;
                server.remove::<Profile, _>(&path).map_err(ctx)?;
            }
        } else if new.link.is_some()
            && (old.metered != new.metered || old.connectivity != new.connectivity)
        {
            let d = server
                .interface::<_, Device>(device_path(new_gen))
                .map_err(ctx)?;
            let (g, e) = (d.get(), d.signal_emitter());
            zbus::block_on(async {
                if old.metered != new.metered {
                    g.metered_changed(e).await?;
                }
                if old.connectivity != new.connectivity {
                    g.ip4_connectivity_changed(e).await?;
                    g.ip6_connectivity_changed(e).await?;
                }
                Ok::<_, zbus::Error>(())
            })
            .map_err(ctx)?;
        }
        Ok(())
    }

    /// Serves and lists the profile for `link`, and gives clients the time to read it. NetworkManager has
    /// its profiles well before it uses them; libnm asks for a new one's settings, and until they come it
    /// gives an active connection that has it as one without a profile, on which GNOME Shell throws. What
    /// is announced after a client's answer reaches it after the answer.
    fn add_profile(
        &self,
        settings: &zbus::blocking::object_server::InterfaceRef<Settings>,
        generation: u32,
        link: &Link,
        nearby: &[Nearby],
    ) -> zbus::Result<()> {
        let path = profile_path(generation);
        self.conn.object_server().at(
            &path,
            Profile {
                link: link.clone(),
                secured: secured(link, nearby),
                state: self.state.clone(),
            },
        )?;
        {
            let mut i = lock(&self.state);
            i.profiles.push((generation, link.uuid()));
            i.profile_read = None;
        }
        let (g, e) = (settings.get(), settings.signal_emitter());
        zbus::block_on(async {
            Settings::new_connection(e, path.as_ref()).await?;
            g.connections_changed(e).await
        })?;
        let start = Instant::now();
        while start.elapsed() < PROFILE_LONGEST {
            let read = lock(&self.state).profile_read;
            if read.is_some_and(|r| r.elapsed() >= PROFILE_QUIET) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }
}

/// Whether the network Android is on asks for a password: only known for one the last scan heard.
fn secured(link: &Link, nearby: &[Nearby]) -> bool {
    link.ssid
        .as_ref()
        .is_some_and(|ssid| nearby.iter().any(|n| &n.ssid == ssid && n.secured))
}

/// Serves the device and active connection for `link`. The device's own interface goes first,
/// so libnm sees the right kind of device from the first `InterfacesAdded`, and so does a VPN's.
fn add_link(
    server: &zbus::blocking::ObjectServer,
    generation: u32,
    link: &Link,
    state: &Shared,
    nearby: &[Nearby],
) -> zbus::Result<()> {
    let (device, active) = (device_path(generation), active_path(generation));
    let profile = profile_path(generation);
    match link.kind {
        Kind::Wifi => {
            // The access point first, so the device never names one that isn't there yet.
            let ap = match &link.ssid {
                Some(ssid) => {
                    let path = ap_path(generation);
                    server.at(
                        &path,
                        AccessPoint {
                            ssid: ssid.clone(),
                            strength: None,
                            secured: secured(link, nearby),
                        },
                    )?;
                    Some(path)
                }
                None => None,
            };
            let mut others = Vec::new();
            for (i, n) in others_of(nearby, link.ssid.as_deref()).enumerate() {
                let path = nearby_path(generation, i);
                server.at(
                    &path,
                    AccessPoint {
                        ssid: n.ssid.clone(),
                        strength: Some(n.strength),
                        secured: n.secured,
                    },
                )?;
                others.push(path);
            }
            server.at(&device, Wireless { ap, others })?
        }
        Kind::Ethernet => server.at(&device, Wired)?,
        Kind::Modem => server.at(&device, Modem)?,
        Kind::Bluetooth => server.at(&device, Bluetooth)?,
        Kind::Generic => server.at(&device, Generic)?,
    };
    server.at(
        &device,
        Device {
            link: link.clone(),
            active: active.clone(),
            profile: profile.clone(),
            state: state.clone(),
        },
    )?;
    if link.vpn {
        server.at(&active, Vpn)?;
    }
    server.at(
        &active,
        Active {
            link: link.clone(),
            device,
            profile,
        },
    )?;
    Ok(())
}

/// The nearby networks that get an access point of their own: not the one Android is on.
fn others_of<'a>(nearby: &'a [Nearby], on: Option<&'a str>) -> impl Iterator<Item = &'a Nearby> {
    nearby.iter().filter(move |n| Some(n.ssid.as_str()) != on)
}

/// Takes away what [`add_link`] served, but the profile.
fn remove_link(
    server: &zbus::blocking::ObjectServer,
    generation: u32,
    link: &Link,
    nearby: usize,
) -> zbus::Result<()> {
    let kind = link.kind;
    let (device, active) = (device_path(generation), active_path(generation));
    server.remove::<Active, _>(&active)?;
    if link.vpn {
        server.remove::<Vpn, _>(&active)?;
    }
    server.remove::<Device, _>(&device)?;
    match kind {
        Kind::Wifi => {
            let gone = server.remove::<Wireless, _>(&device)?;
            if link.ssid.is_some() {
                server.remove::<AccessPoint, _>(ap_path(generation))?;
            }
            for i in 0..nearby {
                server.remove::<AccessPoint, _>(nearby_path(generation, i))?;
            }
            gone
        }
        Kind::Ethernet => server.remove::<Wired, _>(&device)?,
        Kind::Modem => server.remove::<Modem, _>(&device)?,
        Kind::Bluetooth => server.remove::<Bluetooth, _>(&device)?,
        Kind::Generic => server.remove::<Generic, _>(&device)?,
    };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearby_networks_are_read_from_the_host_s_lines() {
        let text = "4\tsecured\tHome\n2\topen\tCafe with spaces\n9\topen\tTooStrong\n\
                    3\tmaybe\tOdd\n1\topen\t\nnot a line\n0\tsecured\tFar\tAway\n";
        let got = parse_nearby(text);
        let n = |ssid: &str, strength, secured| Nearby {
            ssid: ssid.into(),
            strength,
            secured,
        };
        assert_eq!(
            got,
            vec![
                n("Home", 100, true),
                n("Cafe with spaces", 50, false),
                // A tab in a name stays in the name: only the first two split.
                n("Far\tAway", 0, true),
            ]
        );
        // The one Android is on is its own access point, not listed twice.
        let others: Vec<_> = others_of(&got, Some("Home"))
            .map(|n| n.ssid.as_str())
            .collect();
        assert_eq!(others, ["Cafe with spaces", "Far\tAway"]);
        assert_eq!(others_of(&got, None).count(), 3);
        let many: String = (0..50).map(|i| format!("1\topen\tnet{i}\n")).collect();
        assert_eq!(parse_nearby(&many).len(), NEARBY_MOST);
        assert!(nearby_in(std::path::Path::new("/nonexistent")).is_empty());
    }

    fn net(validated: bool, metered: bool, transport: &str) -> Network {
        Network {
            connected: Some(true),
            validated: Some(validated),
            portal: Some(false),
            metered: Some(metered),
            transport: Some(transport.into()),
            interface: None,
            ssid: None,
        }
    }

    #[test]
    fn a_wifi_name_and_signal_come_from_the_hosts_files() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(ssid_in(tmp.path()), None);
        assert_eq!(strength_in(tmp.path()), 0);
        std::fs::write(tmp.path().join("ssid"), "unknown\n").unwrap();
        assert_eq!(ssid_in(tmp.path()), None, "not allowed");
        std::fs::write(tmp.path().join("ssid"), "Home Network\n").unwrap();
        assert_eq!(ssid_in(tmp.path()).as_deref(), Some("Home Network"));
        std::fs::write(tmp.path().join("ssid"), "x".repeat(33)).unwrap();
        assert_eq!(ssid_in(tmp.path()), None, "longer than a name can be");
        for (dbm, want) in [("-50", 100), ("-75", 50), ("-120", 0), ("unknown", 0)] {
            std::fs::write(tmp.path().join("signal"), dbm).unwrap();
            assert_eq!(strength_in(tmp.path()), want);
        }
        // Only Wi-Fi carries a name.
        let mut n = net(true, false, "cellular");
        n.ssid = Some("Home Network".into());
        assert_eq!(ManagerState::from_network(&n).link.unwrap().ssid, None);
        n.transport = Some("wifi".into());
        assert_eq!(
            ManagerState::from_network(&n).link.unwrap().ssid.as_deref(),
            Some("Home Network")
        );
    }

    #[test]
    fn android_networks_map_to_networkmanager_states() {
        let s = ManagerState::from_network(&net(true, false, "wifi"));
        assert_eq!(
            (s.state, s.connectivity, s.metered, s.primary_type.as_str()),
            (70, 4, 2, "802-11-wireless")
        );
        let s = ManagerState::from_network(&net(true, true, "cellular"));
        assert_eq!(
            (s.connectivity, s.metered, s.primary_type.as_str()),
            (4, 1, "gsm")
        );
        // Connected, but no internet: limited.
        let s = ManagerState::from_network(&net(false, false, "wifi"));
        assert_eq!((s.state, s.connectivity), (60, 3));
        // A sign-in page.
        let mut n = net(false, false, "wifi");
        n.portal = Some(true);
        let s = ManagerState::from_network(&n);
        assert_eq!((s.state, s.connectivity), (60, 2));
        // No network.
        let s = ManagerState::from_network(&Network {
            connected: Some(false),
            metered: Some(true),
            transport: Some("wifi".into()),
            ..Default::default()
        });
        assert_eq!(
            (s.state, s.connectivity, s.metered, s.primary_type.as_str()),
            (20, 1, 0, "")
        );
        // Only `connected` known: assume it works.
        let s = ManagerState::from_network(&Network {
            connected: Some(true),
            ..Default::default()
        });
        assert_eq!((s.state, s.connectivity, s.metered), (70, 4, 0));
    }

    #[test]
    fn devices_follow_the_transport_and_interface() {
        let n: Network = serde_json::from_str(
            r#"{"connected":true,"validated":true,"metered":true,"transport":"cellular","interface":"rmnet_data2"}"#,
        )
        .unwrap();
        let link = ManagerState::from_network(&n).link.unwrap();
        assert_eq!(
            (link.kind, link.interface.as_str()),
            (Kind::Modem, "rmnet_data2")
        );
        // A bad or missing name takes the transport's usual one.
        let mut n = net(true, false, "wifi");
        n.interface = Some("../etc".into());
        assert_eq!(
            ManagerState::from_network(&n).link.unwrap().interface,
            "wlan0"
        );
        let link = ManagerState::from_network(&net(true, false, "vpn"))
            .link
            .unwrap();
        assert_eq!(
            (link.kind, link.vpn, link.interface.as_str()),
            (Kind::Generic, true, "tun0")
        );
        // No transport named: a generic device, and no primary type.
        let s = ManagerState::from_network(&Network {
            connected: Some(true),
            ..Default::default()
        });
        assert_eq!(
            (s.link.unwrap().kind, s.primary_type.as_str()),
            (Kind::Generic, "")
        );
        assert!(ManagerState::default().link.is_none());
    }

    fn private_bus() -> Option<(crate::test_support::BusGuard, String)> {
        let daemon = crate::test_support::BusGuard::session()?;
        let addr = daemon.address.clone();
        Some((daemon, addr))
    }

    fn get(conn: &zbus::blocking::Connection, prop: &str) -> zbus::zvariant::OwnedValue {
        let r = conn
            .call_method(
                Some(NAME),
                PATH,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(NAME, prop),
            )
            .unwrap();
        r.body().deserialize().unwrap()
    }

    /// On a private bus: the manager's properties follow the host, and a second one is refused.
    #[test]
    fn serves_connectivity_on_a_bus() {
        let Some((_daemon, addr)) = private_bus() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let connect = || {
            zbus::blocking::connection::Builder::address(addr.as_str())
                .unwrap()
                .build()
                .unwrap()
        };
        let server = Server::serve(connect()).unwrap();
        let client = connect();
        assert_eq!(u32::try_from(get(&client, "Connectivity")).unwrap(), 4);
        let all = crate::dbus_properties::get_all(&client, NAME, PATH);
        assert_eq!(u32::try_from(all["Connectivity"].clone()).unwrap(), 4);
        assert!(
            crate::dbus_properties::get_all(&client, NAME, SETTINGS_PATH).contains_key("Hostname")
        );

        server.set(&net(true, true, "cellular")).unwrap();
        assert_eq!(u32::try_from(get(&client, "Metered")).unwrap(), 1);
        assert_eq!(
            String::try_from(get(&client, "PrimaryConnectionType")).unwrap(),
            "gsm"
        );
        server
            .set(&Network {
                connected: Some(false),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(u32::try_from(get(&client, "Connectivity")).unwrap(), 1);
        assert_eq!(u32::try_from(get(&client, "State")).unwrap(), 20);
        let r = client
            .call_method(Some(NAME), PATH, Some(NAME), "state", &())
            .unwrap();
        assert_eq!(r.body().deserialize::<u32>().unwrap(), 20);

        assert!(Server::serve(connect()).is_err(), "the name is taken");
        drop(server);
    }
    fn managed(conn: &zbus::blocking::Connection) -> zbus::fdo::ManagedObjects {
        conn.call_method(
            Some(NAME),
            ROOT,
            Some("org.freedesktop.DBus.ObjectManager"),
            "GetManagedObjects",
            &(),
        )
        .unwrap()
        .body()
        .deserialize()
        .unwrap()
    }

    fn has(objects: &zbus::fdo::ManagedObjects, path: &str, iface: &str) -> bool {
        objects
            .iter()
            .any(|(p, i)| p.as_str() == path && i.keys().any(|k| k.as_str() == iface))
    }

    /// On a private bus: the object tree has the manager and settings, a device and active connection
    /// while there is a network, and a new device when the network changes.
    #[test]
    fn serves_an_object_tree_on_a_bus() {
        let Some((_daemon, addr)) = private_bus() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let connect = || {
            zbus::blocking::connection::Builder::address(addr.as_str())
                .unwrap()
                .build()
                .unwrap()
        };
        let server = Server::serve(connect()).unwrap();
        let client = connect();
        let o = managed(&client);
        assert!(has(&o, PATH, NAME));
        assert!(has(
            &o,
            SETTINGS_PATH,
            "org.freedesktop.NetworkManager.Settings"
        ));
        assert!(!o.keys().any(|p| p.as_str().contains("/Devices/")));

        let mut wifi = net(true, false, "wifi");
        wifi.interface = Some("wlan1".into());
        server.set(&wifi).unwrap();
        let o = managed(&client);
        let dev = "/org/freedesktop/NetworkManager/Devices/1";
        assert!(has(&o, dev, "org.freedesktop.NetworkManager.Device"));
        assert!(has(
            &o,
            dev,
            "org.freedesktop.NetworkManager.Device.Wireless"
        ));
        assert!(has(
            &o,
            "/org/freedesktop/NetworkManager/ActiveConnection/1",
            "org.freedesktop.NetworkManager.Connection.Active"
        ));
        let primary = get(&client, "PrimaryConnection");
        assert_eq!(
            OwnedObjectPath::try_from(primary).unwrap().as_str(),
            "/org/freedesktop/NetworkManager/ActiveConnection/1"
        );
        let r = client
            .call_method(
                Some(NAME),
                PATH,
                Some(NAME),
                "GetDeviceByIpIface",
                &("wlan1",),
            )
            .unwrap();
        assert_eq!(
            r.body().deserialize::<OwnedObjectPath>().unwrap().as_str(),
            dev
        );

        // Only metered changes: the same device stays.
        let mut metered = wifi.clone();
        metered.metered = Some(true);
        server.set(&metered).unwrap();
        assert!(has(
            &managed(&client),
            dev,
            "org.freedesktop.NetworkManager.Device"
        ));

        // The network's name arrives: a new device, with that network as its one access point.
        assert!(!managed(&client)
            .keys()
            .any(|p| p.as_str().contains("/AccessPoint/")));
        let mut named = metered.clone();
        named.ssid = Some("Home Network".into());
        server.set(&named).unwrap();
        let o = managed(&client);
        let ap = "/org/freedesktop/NetworkManager/AccessPoint/2";
        assert!(has(&o, ap, "org.freedesktop.NetworkManager.AccessPoint"));
        let prop = |path: &str, iface: &str, name: &str| -> zbus::zvariant::OwnedValue {
            client
                .call_method(
                    Some(NAME),
                    path,
                    Some("org.freedesktop.DBus.Properties"),
                    "Get",
                    &(iface, name),
                )
                .unwrap()
                .body()
                .deserialize()
                .unwrap()
        };
        assert_eq!(
            Vec::<u8>::try_from(prop(
                ap,
                "org.freedesktop.NetworkManager.AccessPoint",
                "Ssid"
            ))
            .unwrap(),
            b"Home Network"
        );
        assert_eq!(
            OwnedObjectPath::try_from(prop(
                "/org/freedesktop/NetworkManager/Devices/2",
                "org.freedesktop.NetworkManager.Device.Wireless",
                "ActiveAccessPoint"
            ))
            .unwrap()
            .as_str(),
            ap
        );
        assert_eq!(
            String::try_from(prop(
                "/org/freedesktop/NetworkManager/ActiveConnection/2",
                "org.freedesktop.NetworkManager.Connection.Active",
                "Id"
            ))
            .unwrap(),
            "Home Network"
        );

        // Mobile data: a new modem device takes its place.
        server.set(&net(true, true, "cellular")).unwrap();
        let o = managed(&client);
        assert!(!o.keys().any(|p| p.as_str() == dev));
        assert!(!o.keys().any(|p| p.as_str().contains("/AccessPoint/")));
        assert!(has(
            &o,
            "/org/freedesktop/NetworkManager/Devices/3",
            "org.freedesktop.NetworkManager.Device.Modem"
        ));

        // No network: no device.
        server
            .set(&Network {
                connected: Some(false),
                ..Default::default()
            })
            .unwrap();
        let o = managed(&client);
        assert!(!o.keys().any(|p| p.as_str().contains("/Devices/")));
        assert!(!o.keys().any(|p| p.as_str().contains("/ActiveConnection/")));
        assert_eq!(
            OwnedObjectPath::try_from(get(&client, "PrimaryConnection"))
                .unwrap()
                .as_str(),
            "/"
        );

        drop(server);
    }

    /// On a private bus: whatever Android is on, the active connection has a profile that is listed, that
    /// says the same as it and that names its network. GNOME Shell throws and Plasma Mobile's shell
    /// crashes on one that hasn't (#340).
    #[test]
    fn an_active_connection_always_has_its_profile() {
        const ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
        const SETTINGS: &str = "org.freedesktop.NetworkManager.Settings";
        const PROFILE: &str = "org.freedesktop.NetworkManager.Settings.Connection";
        const DEVICE: &str = "org.freedesktop.NetworkManager.Device";
        let Some((_daemon, addr)) = private_bus() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let connect = || {
            zbus::blocking::connection::Builder::address(addr.as_str())
                .unwrap()
                .build()
                .unwrap()
        };
        let server = Server::serve(connect()).unwrap();
        let client = connect();
        let prop = |path: &str, iface: &str, name: &str| -> OwnedValue {
            client
                .call_method(
                    Some(NAME),
                    path,
                    Some("org.freedesktop.DBus.Properties"),
                    "Get",
                    &(iface, name),
                )
                .unwrap()
                .body()
                .deserialize()
                .unwrap()
        };
        let text = |v: &OwnedValue| v.downcast_ref::<&str>().unwrap().to_string();
        let call = |path: &str, iface: &str, method: &str| {
            client.call_method(Some(NAME), path, Some(iface), method, &())
        };
        let listed = || -> Vec<String> {
            let r = call(SETTINGS_PATH, SETTINGS, "ListConnections").unwrap();
            let paths: Vec<OwnedObjectPath> = r.body().deserialize().unwrap();
            let property = prop(SETTINGS_PATH, SETTINGS, "Connections");
            assert_eq!(
                Vec::<OwnedObjectPath>::try_from(property).unwrap(),
                paths,
                "the property and the method agree"
            );
            paths.iter().map(|p| p.to_string()).collect()
        };
        let settings = |path: &str| -> Sections {
            let r = call(path, PROFILE, "GetSettings").unwrap();
            r.body().deserialize().unwrap()
        };
        assert!(listed().is_empty(), "no network yet");

        let mut named = net(true, false, "wifi");
        named.ssid = Some("Home Network".into());
        let unknown = Network {
            connected: Some(true),
            ..Default::default()
        };
        let mut before: Option<String> = None;
        for (n, id, kind) in [
            (net(true, false, "wifi"), "Android Wi-Fi", "802-11-wireless"),
            (named, "Home Network", "802-11-wireless"),
            (
                net(true, false, "ethernet"),
                "Android Ethernet",
                "802-3-ethernet",
            ),
            (net(true, true, "cellular"), "Android mobile data", "gsm"),
            (
                net(true, true, "bluetooth"),
                "Android Bluetooth tethering",
                "bluetooth",
            ),
            (net(true, false, "vpn"), "Android VPN", "vpn"),
            (unknown, "Android network", "generic"),
        ] {
            server.set(&n).unwrap();
            let active = OwnedObjectPath::try_from(get(&client, "PrimaryConnection")).unwrap();
            let profile = OwnedObjectPath::try_from(prop(&active, ACTIVE, "Connection")).unwrap();
            assert_eq!(listed(), [profile.as_str()], "{id}");
            let s = settings(&profile);
            let c = &s["connection"];
            assert_eq!(text(&c["id"]), id);
            assert_eq!(text(&c["type"]), kind);
            for (section, active_name) in [("id", "Id"), ("uuid", "Uuid"), ("type", "Type")] {
                assert_eq!(c[section], prop(&active, ACTIVE, active_name), "{id}");
            }
            // The section for its type is there, and a Wi-Fi one names its network.
            assert!(s.contains_key(kind), "{id}: {s:?}");
            if kind == "802-11-wireless" {
                let ssid = s[kind]["ssid"].try_clone().unwrap();
                assert_eq!(Vec::<u8>::try_from(ssid).unwrap(), id.as_bytes());
            }
            let is_vpn = bool::try_from(prop(&active, ACTIVE, "Vpn")).unwrap();
            assert_eq!(is_vpn, kind == "vpn");
            assert_eq!(
                has(
                    &managed(&client),
                    &active,
                    "org.freedesktop.NetworkManager.VPN.Connection"
                ),
                is_vpn
            );
            let device = current_device(&server.state).unwrap();
            let used = prop(&device, DEVICE, "ActiveConnection");
            assert_eq!(OwnedObjectPath::try_from(used).unwrap(), active);
            let available = prop(&device, DEVICE, "AvailableConnections");
            assert_eq!(
                Vec::<OwnedObjectPath>::try_from(available).unwrap(),
                std::slice::from_ref(&profile)
            );
            let by_uuid = client
                .call_method(
                    Some(NAME),
                    SETTINGS_PATH,
                    Some(SETTINGS),
                    "GetConnectionByUuid",
                    &(text(&c["uuid"]),),
                )
                .unwrap();
            assert_eq!(
                by_uuid.body().deserialize::<OwnedObjectPath>().unwrap(),
                profile
            );
            assert!(call(&profile, PROFILE, "Delete").is_err(), "Android's");
            if let Some(last) = before.replace(profile.to_string()) {
                assert!(call(&last, PROFILE, "GetSettings").is_err(), "it went");
            }
        }

        server
            .set(&Network {
                connected: Some(false),
                ..Default::default()
            })
            .unwrap();
        assert!(listed().is_empty());
        drop(server);
    }

    /// A client is told of a profile before the active connection that has it, and that it went only
    /// after its connection did.
    #[test]
    fn a_profile_comes_before_its_connection_and_goes_after_it() {
        let Some((_daemon, addr)) = private_bus() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let connect = || {
            zbus::blocking::connection::Builder::address(addr.as_str())
                .unwrap()
                .build()
                .unwrap()
        };
        let server = Server::serve(connect()).unwrap();
        let client = connect();
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(NAME)
            .unwrap()
            .build();
        let signals =
            zbus::blocking::MessageIterator::for_match_rule(rule, &client, Some(256)).unwrap();
        server.set(&net(true, false, "wifi")).unwrap();
        server
            .set(&Network {
                connected: Some(false),
                ..Default::default()
            })
            .unwrap();
        let mut seen = Vec::new();
        for m in signals {
            let m = m.unwrap();
            let h = m.header();
            let member = h.member().unwrap().to_string();
            match member.as_str() {
                "NewConnection" | "ConnectionRemoved" => seen.push(member.clone()),
                "PropertiesChanged" => {
                    let body = m.body();
                    let (_, changed, _): (String, HashMap<String, OwnedValue>, Vec<String>) =
                        body.deserialize().unwrap();
                    if changed.contains_key("ActiveConnections") {
                        seen.push("ActiveConnections".into());
                    }
                }
                _ => {}
            }
            if member == "ConnectionRemoved" {
                break;
            }
        }
        assert_eq!(
            seen,
            [
                "NewConnection",
                "ActiveConnections",
                "ActiveConnections",
                "ConnectionRemoved"
            ]
        );
        drop(server);
    }

    /// A network that asks for a password has a profile that says so, or clients take it for another
    /// network than the access point's.
    #[test]
    fn a_secured_network_s_profile_matches_its_access_point() {
        let mut n = net(true, false, "wifi");
        n.ssid = Some("Home".into());
        let link = ManagerState::from_network(&n).link.unwrap();
        let open = link.settings(false);
        assert!(!open.contains_key("802-11-wireless-security"));
        assert!(!open["802-11-wireless"].contains_key("security"));
        let secured = link.settings(true);
        assert_eq!(
            *secured["802-11-wireless"]["security"],
            Value::from("802-11-wireless-security")
        );
        let security = &secured["802-11-wireless-security"];
        assert_eq!(*security["key-mgmt"], Value::from("wpa-psk"));
        assert!(!security.contains_key("psk"));
    }

    /// libnm's own view, through `nmcli`, where it is installed.
    #[test]
    fn nmcli_sees_android_networks() {
        let nmcli = |addr: &str, args: &[&str]| {
            std::process::Command::new("nmcli")
                .args(args)
                .env("DBUS_SYSTEM_BUS_ADDRESS", addr)
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        };
        let Some((_daemon, addr)) = private_bus() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        if std::process::Command::new("nmcli")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("skipped: no nmcli");
            return;
        }
        let conn = zbus::blocking::connection::Builder::address(addr.as_str())
            .unwrap()
            .build()
            .unwrap();
        let server = Server::serve(conn).unwrap();
        let mut wifi = net(true, true, "wifi");
        wifi.interface = Some("wlan0".into());
        server.set(&wifi).unwrap();

        let general = nmcli(
            &addr,
            &["-t", "-f", "RUNNING,STATE,CONNECTIVITY", "general"],
        );
        assert_eq!(
            general.as_deref().map(str::trim),
            Some("running:connected:full")
        );
        let devices = nmcli(
            &addr,
            &["-t", "-f", "DEVICE,TYPE,STATE,CONNECTION", "device"],
        );
        assert_eq!(
            devices.as_deref().map(str::trim),
            Some("wlan0:wifi:connected:Android Wi-Fi")
        );
        let active = nmcli(
            &addr,
            &[
                "-t",
                "-f",
                "NAME,TYPE,DEVICE",
                "connection",
                "show",
                "--active",
            ],
        );
        assert_eq!(
            active.as_deref().map(str::trim),
            Some("Android Wi-Fi:802-11-wireless:wlan0")
        );
        // Its profile, by name.
        let fields = "connection.id,connection.type,802-11-wireless.ssid";
        let profile = nmcli(
            &addr,
            &["-g", fields, "connection", "show", "Android Wi-Fi"],
        );
        assert_eq!(
            profile.as_deref().map(str::trim),
            Some("Android Wi-Fi\n802-11-wireless\nAndroid Wi-Fi")
        );
        // Nothing to change from the guest.
        assert!(nmcli(&addr, &["device", "disconnect", "wlan0"]).is_none());
        assert!(nmcli(&addr, &["connection", "delete", "Android Wi-Fi"]).is_none());

        drop(server);
    }
}
