//! The runtime's end of the socket to the host app.

use crate::proto::{self, Frame, Msg, System, Target};
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// What the host has sent and nobody has taken yet.
#[derive(Default)]
pub struct Inbox {
    pub system: Option<System>,
    pub frame: Option<Frame>,
    pub targets: Vec<(Target, String)>,
    pub closed: bool,
}

pub struct Conn {
    writer: UnixStream,
    pub inbox: Arc<(Mutex<Inbox>, Condvar)>,
}

/// A stream socket connected to the abstract name `name`.
fn connect(name: &str) -> std::io::Result<UnixStream> {
    unsafe {
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let fd = OwnedFd::from_raw_fd(fd);
        let mut addr: libc::sockaddr_un = std::mem::zeroed();
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let bytes = name.as_bytes();
        if bytes.is_empty() || bytes.len() + 1 > addr.sun_path.len() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "socket name",
            ));
        }
        // sun_path[0] stays 0: the abstract namespace.
        for (i, b) in bytes.iter().enumerate() {
            addr.sun_path[i + 1] = *b as libc::c_char;
        }
        let len = (std::mem::size_of::<libc::sa_family_t>() + 1 + bytes.len()) as libc::socklen_t;
        if libc::connect(
            fd.as_raw_fd(),
            (&addr as *const libc::sockaddr_un).cast(),
            len,
        ) != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(UnixStream::from(fd))
    }
}

/// The uid of the process at the other end.
fn peer_uid(s: &UnixStream) -> Option<u32> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let r = unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    (r == 0).then_some(cred.uid)
}

impl Conn {
    /// Connects to the host named by `DROIDC_XR_SOCKET`. An abstract name can be taken by any
    /// program on the device, so when the host says which user it runs as (`DROIDC_XR_UID`), a
    /// listener of any other user is refused: it would get the app's frames and choose its poses.
    pub fn open() -> Option<Conn> {
        let name = std::env::var("DROIDC_XR_SOCKET")
            .ok()
            .filter(|s| !s.is_empty())?;
        let stream = connect(&name).ok()?;
        if let Some(want) = std::env::var("DROIDC_XR_UID")
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
        {
            if peer_uid(&stream) != Some(want) {
                return None;
            }
        }
        let inbox = Arc::new((Mutex::new(Inbox::default()), Condvar::new()));
        let mut reader = stream.try_clone().ok()?;
        let shared = inbox.clone();
        std::thread::Builder::new()
            .name("xrshim".into())
            .spawn(move || {
                loop {
                    let msg = proto::read(&mut reader);
                    let (lock, wake) = &*shared;
                    let mut inbox = lock.lock().unwrap_or_else(|e| e.into_inner());
                    match msg {
                        Ok(Some(Msg::System(s))) => inbox.system = Some(s),
                        Ok(Some(Msg::Frame(f))) => inbox.frame = Some(f),
                        Ok(Some(Msg::State(t, why))) => inbox.targets.push((t, why)),
                        // Something a later host says, or one of the guest's own messages: not for us.
                        Ok(_) => continue,
                        Err(_) => {
                            inbox.closed = true;
                            wake.notify_all();
                            return;
                        }
                    }
                    wake.notify_all();
                }
            })
            .ok()?;
        Some(Conn {
            writer: stream,
            inbox,
        })
    }

    pub fn send(&mut self, msg: &Msg) -> bool {
        self.writer.write_all(&msg.encode()).is_ok()
    }

    /// Waits until `take` finds what it wants in the inbox, the host goes away, or `limit` passes.
    pub fn wait<T>(
        inbox: &Arc<(Mutex<Inbox>, Condvar)>,
        limit: Duration,
        mut take: impl FnMut(&mut Inbox) -> Option<T>,
    ) -> Option<T> {
        let (lock, wake) = &**inbox;
        let end = Instant::now() + limit;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(v) = take(&mut guard) {
                return Some(v);
            }
            let now = Instant::now();
            if guard.closed || now >= end {
                return None;
            }
            guard = wake
                .wait_timeout(guard, end - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        // Ends the reader thread's read.
        let _ = self.writer.shutdown(std::net::Shutdown::Both);
    }
}
