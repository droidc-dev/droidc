//! An xdg-desktop-portal backend for Linux apps on Android.
//!
//! On a Linux desktop an app asks [xdg-desktop-portal](https://flatpak.github.io/xdg-desktop-portal/) for
//! what it can't just take: a file the person picks, the camera, a printer. The portal's frontend has the
//! desktop's own backend draw the question. Here the desktop is Android, so this backend hands each
//! question to the Android app beside it, the [`Host`], and gives the app what comes back.
//!
//! A host implements [`Host`]: it lists what it can do ([`Feature`]), takes [`Request`]s, and gives its
//! [`Answer`]s to the [`Backend`] it started. Everything else is here: the D-Bus interfaces, where files
//! go, the document store that stands in for `xdg-document-portal` without FUSE ([`documents`]), and what
//! tells the frontend to use all of it ([`registration`]).
//!
//! `droidc host-link` is such a host, whose requests are lines to Selkie.

#![cfg(unix)]

pub mod access;
pub mod app_chooser;
mod asks;
mod backend;
pub mod dbus_properties;
pub mod documents;
pub mod error;
pub mod file_chooser;
mod host;
pub mod inhibit;
pub mod notification;
pub mod print;
pub mod registration;
pub mod screencast;
pub mod settings;
pub mod wallpaper;
pub mod xdg;

#[cfg(test)]
mod fake;
/// droidc's, rather than a second copy.
#[cfg(test)]
#[allow(dead_code)]
#[path = "../../droidc/src/test_support.rs"]
mod test_support;

pub use backend::{Backend, BUS_NAME, OBJECT_PATH};
pub use error::{Error, ErrorKind, Result};
pub use host::{Answer, Feature, Host, Request};
pub use settings::Appearance;
