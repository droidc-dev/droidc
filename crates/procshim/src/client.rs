//! Asks the spawn-server who a process is: one line there, `{"identify":PID}`, and back an empty
//! `{"waiting":""}` (it is alive) and `{"identity":"flatpak"|"guest"|"unknown"}`, the first with the
//! sandbox's `/.flatpak-info` attached as `SCM_RIGHTS`. The server's half is in droidc's `spawn.rs`.

use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::time::Duration;

/// A longer reply is not this protocol's.
const MAX_REPLY: usize = 4096;

#[derive(Debug)]
pub enum Answer {
    /// In a Flatpak's sandbox, with this `/.flatpak-info`.
    Flatpak(OwnedFd),
    Guest,
    Unknown,
}

/// Who `pid` is; `None` in a guest without a spawn-server, which then has no sandboxes of droidc's. A
/// server that should be there and isn't is no reason to take a sandboxed program for another: `Unknown`.
pub fn identify(pid: u32) -> Option<Answer> {
    let name = std::env::var_os("DROIDC_SPAWNER").filter(|n| !n.is_empty())?;
    Some(ask(name.as_bytes(), pid).unwrap_or_else(|e| {
        if tracing() {
            let _ = writeln!(io::stderr(), "procshim: {pid}: no answer: {e}");
        }
        Answer::Unknown
    }))
}

/// `PROCSHIM_TRACE` in the environment: say what was asked and answered, on stderr.
pub fn tracing() -> bool {
    std::env::var_os("PROCSHIM_TRACE").is_some()
}

fn ask(name: &[u8], pid: u32) -> io::Result<Answer> {
    let mut sock = UnixStream::connect_addr(&SocketAddr::from_abstract_name(name)?)?;
    // Any app on the device can take a name nobody listens on.
    let (ours, _) = UnixStream::pair()?;
    if peer_uid(&sock)? != peer_uid(&ours)? {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    sock.set_read_timeout(Some(Duration::from_secs(5)))?;
    sock.set_write_timeout(Some(Duration::from_secs(5)))?;
    sock.write_all(format!("{{\"identify\":{pid}}}\n").as_bytes())?;
    let mut reply = Vec::new();
    let mut info = None;
    loop {
        let mut buf = [0u8; 512];
        let (n, fd) = receive(&sock, &mut buf)?;
        info = fd.or(info);
        reply.extend_from_slice(&buf[..n]);
        while let Some(end) = reply.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = reply.drain(..=end).collect();
            match &line[..end] {
                br#"{"waiting":""}"# => {}
                br#"{"identity":"flatpak"}"# => {
                    return info
                        .map(Answer::Flatpak)
                        .ok_or_else(|| io::ErrorKind::InvalidData.into())
                }
                br#"{"identity":"guest"}"# => return Ok(Answer::Guest),
                _ => return Ok(Answer::Unknown),
            }
        }
        if n == 0 || reply.len() > MAX_REPLY {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    }
}

/// The peer's uid as the kernel has it. `getuid()` may be faked (proot's `-0`), so ours is read this way
/// too, from a socketpair.
fn peer_uid(sock: &UnixStream) -> io::Result<libc::uid_t> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: a valid socket and an out-buffer of the size given.
    let r = unsafe {
        libc::getsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(cred.uid)
}

/// One `recvmsg`, with room for one descriptor.
fn receive(sock: &UnixStream, buf: &mut [u8]) -> io::Result<(usize, Option<OwnedFd>)> {
    // u64 elements keep the control buffer aligned for cmsghdr.
    let mut control = [0u64; 8];
    // SAFETY: CMSG_SPACE only computes a size.
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) };
    assert!(space as usize <= std::mem::size_of_val(&control));
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    // SAFETY: an all-zero msghdr is valid; the pointers set below outlive the call.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = space as _;
    let n = loop {
        // SAFETY: a valid socket and a msghdr whose buffers are live and sized as declared.
        let n = unsafe { libc::recvmsg(sock.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n >= 0 {
            break n as usize;
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    };
    let mut fd = None;
    // SAFETY: walking the control messages the kernel just wrote into `msg`; the received descriptor is new
    // in our table and owned by nothing else.
    unsafe {
        let c = libc::CMSG_FIRSTHDR(&msg);
        if !c.is_null()
            && (*c).cmsg_level == libc::SOL_SOCKET
            && (*c).cmsg_type == libc::SCM_RIGHTS
            && (*c).cmsg_len as usize
                >= libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as u32) as usize
        {
            let raw = std::ptr::read_unaligned(libc::CMSG_DATA(c).cast::<libc::c_int>());
            fd = Some(OwnedFd::from_raw_fd(raw));
        }
    }
    Ok((n, fd))
}
