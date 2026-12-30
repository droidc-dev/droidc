//! `LD_PRELOAD` shim that lets the guest's portals see which Flatpak a process is (droidc #344).
//!
//! `flatpak-portal`, `xdg-desktop-portal`, GNOME Shell and PipeWire identify a program by opening
//! `/proc/PID/root/.flatpak-info`. A sandbox droidc's `bwrap` started has no root the kernel knows of, so
//! that file is never there. The spawn-server that started the sandbox knows better, and this library asks
//! it (droidc's `sandboxes.rs` says how it can tell):
//!
//! | The program opens | and PID is in a Flatpak's sandbox | PID is the guest's | nobody can say |
//! |---|---|---|---|
//! | `/proc/PID/root` | a directory that stands for that root | the real one, or the guest's `/` where Android refuses it | `EACCES` |
//! | `.flatpak-info` in it, or by its whole path | the sandbox's, from the server | not there | `EACCES` |
//! | `/proc/PID/status`, once it asked about a Flatpak | with a second pid in `NSpid` | as it is | as it is |
//!
//! `EACCES` is what the portals take for "refuse this caller". A file that isn't there would mean a program
//! outside any sandbox, which may do more than a sandboxed one.
//!
//! The last row is for `flatpak-portal`. It tells an app the pid of a process it had started, as the app
//! sees it, from the last but one number in `NSpid`: a sandbox has a pid namespace of its own, so there
//! are two or more. Here there is one namespace and one number, and it gave up. Chromium and Electron need
//! that pid. Both numbers are the same because the pid is the same everywhere.
//!
//! It also answers `/proc/1/cgroup` where Android hides process 1, as on a host whose process 1 is systemd.
//! libsystemd reads it first in every lookup of a process's unit or session, and fails without it instead
//! of finding none (#342).
//!
//! Every other open passes through: a path is compared where it is and nothing is allocated (droidc #221).
//!
//! Layout: [`path`] is safe Rust with unit tests, [`client`] makes the socket calls, and `ffi` exports the
//! C symbols and calls the real ones (`dlsym(RTLD_NEXT)`).
//!
//! Environment: `DROIDC_SPAWNER` (the server's abstract socket name; without one nothing changes) and
//! `PROCSHIM_TRACE` (log each answer to stderr).

pub mod client;
pub mod path;

// The exports would override libc's own symbols in the unit-test binary.
#[cfg(not(test))]
mod ffi;
