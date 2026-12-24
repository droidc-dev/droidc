//! `LD_PRELOAD` shim that stands in for `/dev/udmabuf` where Android has none.
//!
//! Mesa's software Vulkan (lavapipe) can only export an image as a dma-buf by wrapping a memfd with
//! `/dev/udmabuf`, and a nested compositor such as gamescope refuses to start on a Vulkan device
//! that cannot export one. An Android app has no `/dev/udmabuf` (and no other way to make a dma-buf
//! from a guest process), so lavapipe's allocation fails and gamescope aborts.
//!
//! A dma-buf made from a memfd is the memfd's pages under another file type: whoever receives it
//! maps it and reads the same bytes. So this library hands out the memfd itself:
//!
//! - an `open` of `/dev/udmabuf` that fails because the device is missing or forbidden returns a
//!   marker file instead ([`udmabuf::MAGIC`]); a real device is never replaced;
//! - `ioctl(UDMABUF_CREATE)` and `UDMABUF_CREATE_LIST` on a marker return a duplicate of the memfd
//!   they name, when they ask for all of it from offset 0 ([`udmabuf::whole`]);
//! - `epoll_ctl(EPOLL_CTL_ADD)` on a regular file fails with `EPERM`, and a compositor polls a
//!   buffer to learn that rendering into it has finished. Software rendering has finished by the
//!   time the buffer is handed over, so an eventfd that is already readable is polled in the
//!   file's place ([`poll`]), once (`EPOLLONESHOT`), until the caller removes it.
//!
//! What it does not do: the stand-in has no fences and no `DMA_BUF_IOCTL_*`, and a consumer that
//! imports it into a GPU driver is refused, as it would be for any fd that is not a dma-buf. The
//! consumer has to map it, which the compositors droidc's hosts ship do.
//!
//! Layout: [`udmabuf`] and [`poll`] are safe Rust with unit tests; `ffi` exports the C symbols and
//! falls through to the real libc functions (found with `dlsym(RTLD_NEXT)`).
//!
//! Environment: `BUFSHIM_TRACE` (log each stand-in to stderr), `BUFSHIM_UDMABUF` (another device
//! path, for tests).

pub mod poll;
pub mod udmabuf;

// The exports would override libc's own symbols in the unit-test binary.
#[cfg(not(test))]
mod ffi;
