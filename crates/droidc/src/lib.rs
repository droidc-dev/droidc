//! droidc engine library.
/// `0.1.0 (9cf69ff)`: the package version and, when known, the git revision it was built from.
pub const VERSION: &str = env!("DROIDC_VERSION");

/// Bump on any breaking change to the CLI output or NDJSON events in `docs/design-mvp.md` that Selkie parses.
pub const HOST_LINK_PROTOCOL: u32 = 1;
/// What this engine can do that an older one with the same protocol could not, for `version`:
/// `enter-seal` is `enter --seal` and `seal-check`, `enter-join` is `enter --join`.
pub const FEATURES: &[&str] = &[
    "enter-seal",
    "enter-join",
    "gamepad",
    "openxr",
    "gc-plan",
    "launcher-direct",
];

/// Short git revision droidc was built from, `-dirty` if the tree had changes; `None` if unknown.
pub fn git_rev() -> Option<&'static str> {
    Some(env!("DROIDC_GIT_REV")).filter(|r| !r.is_empty())
}

pub mod access;
mod accessibility;
pub mod adb;
pub mod app_chooser;
pub mod apps;
pub mod artifact;
pub mod asks;
pub mod audio;
pub mod audio_in;
pub mod awake;
pub mod bluez;
pub mod boot;
pub mod bridge;
pub mod broker;
pub mod bwrap;
pub mod calendar;
pub mod camera_in;
pub mod cgroups;
pub mod contacts;
pub mod data_dirs;
pub mod dbus_properties;
pub mod deploy;
pub mod direct;
pub mod displays;
pub mod dnd;
pub mod doctor;
pub mod documents;
pub mod enter;
pub mod error;
pub mod etcmerge;
pub mod events;
pub mod feedback;
pub mod file_chooser;
mod fonts;
pub mod fprint;
pub mod fsutil;
pub mod gamepad;
pub mod geoclue;
pub mod gsd;
pub mod host_link;
mod icons;
pub mod journal;
pub mod layout;
pub mod link;
pub mod logcat;
pub mod login1;
pub mod manager;
pub mod media;
pub mod memory;
pub mod modem;
pub mod network;
pub mod notification_settings;
pub mod notifications;
pub mod notify_fallback;
pub mod notify_image;
pub mod notify_rate;
pub mod open;
pub mod ownership;
mod phoc;
pub mod platform;
pub mod polkit;
pub mod portal_start;
pub mod power_profiles;
pub mod print;
pub mod record;
pub mod registry;
pub mod sandboxes;
pub mod screencast;
pub mod seal;
pub mod secret_dh;
pub mod secrets;
mod self_exec;
pub mod sensors;
pub mod session;
pub mod session_env;
pub mod session_manager;
pub mod soft_render;
pub mod spawn;
pub mod status;
pub mod storage;
pub mod supervise;
pub mod system_settings;
pub mod systemd1;
#[doc(hidden)]
pub mod test_support;
pub mod unpack;
pub mod upower;
pub mod usb;
pub mod usersvc;
pub mod verify_glue;
pub mod wallpaper;
