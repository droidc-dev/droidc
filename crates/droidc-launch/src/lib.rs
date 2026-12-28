//! The direct launcher: runs a guest program without a tracer.
//!
//! See `docs/design/direct-launcher.md`. In short: the launcher maps the guest program and its loader
//! itself (Android will not `execve` a file in app storage), installs a seccomp filter that traps the
//! calls that take a path or report identity, and answers them from its SIGSYS handler with the guest's
//! view of the file system.
#![no_std]

#[cfg(test)]
extern crate std;

pub mod calls;
pub mod filter;
pub mod handler;
pub mod l2s;
pub mod lift;
pub mod load;
pub mod nr;
pub mod path;
pub mod start;
pub mod sys;
