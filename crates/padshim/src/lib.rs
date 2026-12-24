//! `LD_PRELOAD` shim that gives guest programs the host's game controllers without root.
//!
//! Android gives a controller's input to the app on screen. Only root can make a kernel input
//! device from it (`droidc gamepad`); without root, the host (Selkie) writes a placeholder file at
//! `/dev/input/eventN` for each controller, and this library makes that file read as an evdev
//! device to the program that opens it:
//!
//! - `open` of a placeholder ([`desc::parse`]) returns a socket connected to the host
//!   (`DROIDC_PAD_SOCKET`, an abstract name), after checking the host runs as the same uid and
//!   saying which controller it is for. The host writes `struct input_event`s on it, so `read`,
//!   `poll` and `epoll` need nothing from this library;
//! - `ioctl` on that socket answers the evdev questions a game asks ([`desc::answer`]): the name
//!   and ids, which buttons and axes there are, their ranges. Uploading and erasing a rumble
//!   effect is told to the host as a record on the socket; playing one is the program's own
//!   `write`, which goes to the host as it is;
//! - `stat` of a placeholder says it is a character device with its own number, since SDL tells
//!   controllers apart by that.
//!
//! What it does not do: `/dev/input/js*`; udev (nothing announces the device, so a program must
//! look in `/dev/input` itself: `SDL_JOYSTICK_DISABLE_UDEV=1` for SDL); a descriptor passed to
//! another process or duplicated (the answers are kept by descriptor number); static programs;
//! 32-bit programs.
//!
//! Environment: `DROIDC_PAD_SOCKET`, `PADSHIM_DIR` (another directory than `/dev/input/`, for
//! tests).

pub mod desc;

// The exports would override libc's own symbols in the unit-test binary.
#[cfg(all(not(test), target_pointer_width = "64"))]
mod ffi;
