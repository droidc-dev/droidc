//! `sudo`, `su` and `pkexec` in the guest, by asking the host to start a second launcher as root
//! (Selkie #9, droidc #10/#11).
//!
//! A shim inside the guest cannot start proot itself: the guest is already traced by proot, and proot
//! is not in the image. So the host side, `droidc spawn-server`, listens on an abstract socket and
//! starts the launcher the host gave it (proot with `-0`, i.e. fake root in the same container). The
//! guest shim, `droidc spawn`, passes its own stdin, stdout and stderr over the socket, so the root
//! command shares the terminal, and exits with the child's status.
//!
//! Only the host decides what the launcher is: a request carries a command, a working directory and an
//! environment, never a rootfs, binds or launcher flags. The server checks the peer's uid, because any
//! app on the device can connect to an abstract socket.
//!
//! What this is not: real root. The second proot fakes uid 0 the same way DroidDeck does, so
//! file ownership and capabilities are proot's illusion, and nothing escapes the app's own uid.
//!
//! Asking first. With `DROIDC_SPAWNER_ASK=1` in the server's environment, every root command waits
//! for the host's answer before it starts (a `bwrap` sandbox runs as the caller, so it never asks).
//! The question goes to the server's stdout and the answer comes back on its stdin, one JSON object
//! per line, so only the process that started the server can answer: nothing in the guest can reach
//! those pipes. The host gets
//!
//! ```text
//! {"ask":{"id":1,"via":"sudo","argv":["dnf","install","-y","git"],"cwd":"/root","from":"bash"}}
//! {"settled":{"id":1,"allowed":true,"by":"host"}}
//! ```
//!
//! `via` is the shim that asked, `from` the name of the process that ran it (the guest's own word:
//! a hint, not something the host can verify), and `settled` says how a question ended: answered by
//! the host, given up by the caller (Ctrl-C, or the shim went away), or refused because nobody is
//! listening any more (`by` is `host`, `caller` or `nobody`). The host answers with
//!
//! ```text
//! {"answer":{"id":1,"allow":true,"remember":false}}
//! {"forget":true}
//! ```
//!
//! `remember` allows every later root command of this server without asking, until `forget` or the
//! server ends (Selkie runs one per container, for as long as the container runs). While it waits,
//! the shim says so on its stderr; a refusal ends it with status 1, as a refused `sudo` does. Asked
//! commands also get a fixed `PATH` and none of the variables `sudo` drops, whatever the shim sent,
//! so what the host approved is what runs.
//!
//! `sudo -n` / `--non-interactive` never prompts: the request says `"non_interactive":true`, and a
//! server that would have to ask answers at once, without a question to the host, that "a password is
//! required" (status 1, as real `sudo -n` does). A grant the host already made with `remember` still
//! counts, so `sudo -n true` succeeds silently after it. Scripts use it to find out whether they can
//! escalate without bothering the user. `sudo -nv` answers the same question, by running `true`.
//!
//! The server immediately acknowledges connections with an empty `Waiting`, and sends `Started`
//! for both root commands and sandboxes. The client waits at most 15 seconds for its first reply
//! (`DROIDC_SPAWNER_TIMEOUT_MS` overrides this), not for the user's answer. Terminal signals before
//! `Started` exit the shim; afterwards the first of each kind is forwarded and a repeat exits it.
//! `DROIDC_SPAWN_DEBUG=1` logs accepted connections and replies on the server's stderr.

use crate::error::{Context, Error, Result};
use crate::sandboxes::{Owner, Sandboxes};
use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use rustix::net::{
    AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, SocketAddrUnix, SocketFlags, SocketType,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, Stdio};

/// The guest environment variable naming the server's abstract socket (without the leading NUL).
pub const SOCKET_ENV: &str = "DROIDC_SPAWNER";
/// Set (to anything but `0`) in the server's environment: ask the host before each root command.
pub const ASK_ENV: &str = "DROIDC_SPAWNER_ASK";
/// First-reply deadline in milliseconds (default 15 seconds), not a deadline for host approval.
pub const TIMEOUT_ENV: &str = "DROIDC_SPAWNER_TIMEOUT_MS";
/// Enable debug diagnostics for accepted connections and replies on the server's stderr.
pub const DEBUG_ENV: &str = "DROIDC_SPAWN_DEBUG";
/// Where the shims are bound in the guest (`shell-spec`), all of them the guest droidc binary.
/// `bwrap` is `crate::bwrap`, the rest are root commands.
pub const SHIMS: [&str; 4] = [
    "/usr/bin/sudo",
    "/usr/bin/su",
    "/usr/bin/pkexec",
    crate::bwrap::SHIM,
];
/// Descriptors one request may carry (stdin, stdout, stderr and a sandbox's).
const MAX_FDS: usize = 3 + crate::bwrap::MAX_FDS;
/// Variables a request never carries, as `sudo` also refuses to pass them on.
const UNSAFE_ENV: [&str; 6] = [
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "LD_AUDIT",
    "BASH_ENV",
    "ENV",
    "PYTHONPATH",
];

/// What the guest shim asks for. The launcher, the container and the rootfs are the server's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub argv: Vec<String>,
    pub cwd: String,
    pub env: BTreeMap<String, String>,
    /// A `bwrap` request: run in a sandbox of its own, as the caller, instead of in the container as
    /// root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<crate::bwrap::Sandbox>,
    /// The shim that asked (`sudo`, `su`, `pkexec`, `spawn`), shown to the host when it is asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    /// `sudo -n`: never wait for the host. A root command that is not already allowed fails at once.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub non_interactive: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum Message {
    /// Forward a signal to the running child.
    Signal {
        signal: i32,
    },
    /// The child's exit code (128 + signal when killed), or why it could not run.
    Done {
        status: i32,
    },
    Failed {
        error: String,
    },
    /// A command started. For a sandbox, the pid of its first process, for `bwrap --info-fd`.
    Started {
        pid: u32,
    },
    /// The command waits for the host's answer (what to tell the user meanwhile).
    Waiting {
        waiting: String,
    },
    /// The host said no (why, for the user).
    Refused {
        refused: String,
    },
    /// Who a process is (`Identify`).
    Identity {
        identity: Identity,
    },
}

/// A question instead of a request, from `crates/procshim`: which sandbox `identify` (a pid) is in.
#[derive(Debug, Serialize, Deserialize)]
struct Identify {
    identify: u32,
}

/// The answer. With `Flatpak` comes a descriptor: the sandbox's `/.flatpak-info`, which can only be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Identity {
    /// In a Flatpak's sandbox.
    Flatpak,
    /// Outside any, as far as a portal is concerned.
    Guest,
    /// Gone, or nobody can say.
    Unknown,
}

/// Signals that mean the caller gave up on a root command it is still waiting for.
const GIVE_UP: [i32; 4] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];

/// A line the server writes for the host when it asks (see the module docs).
#[derive(Debug, Serialize)]
#[serde(rename_all = "lowercase")]
enum Ask<'a> {
    Ask {
        id: u64,
        via: &'a str,
        argv: &'a [String],
        cwd: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        from: Option<&'a str>,
    },
    Settled {
        id: u64,
        allowed: bool,
        by: &'static str,
    },
}

/// A line the host writes back.
#[derive(Debug, Default, Deserialize)]
struct HostLine {
    #[serde(default)]
    answer: Option<Answer>,
    #[serde(default)]
    forget: bool,
}

#[derive(Debug, Deserialize)]
struct Answer {
    id: u64,
    allow: bool,
    #[serde(default)]
    remember: bool,
}

enum Verdict {
    Allow {
        remember: bool,
    },
    Deny,
    /// Nobody will answer: the host closed the server's stdin.
    Nobody,
}

/// Asks the host before root commands: questions out on one stream, answers in on another.
pub struct Asker {
    out: std::sync::Mutex<Box<dyn Write + Send>>,
    waiting: std::sync::Mutex<std::collections::HashMap<u64, std::sync::mpsc::Sender<Verdict>>>,
    next: std::sync::atomic::AtomicU64,
    remembered: std::sync::atomic::AtomicBool,
    gone: std::sync::atomic::AtomicBool,
}

impl Asker {
    /// Questions go to `out`; answers are read from `input` on a thread of their own.
    pub fn new(
        out: Box<dyn Write + Send>,
        input: impl BufRead + Send + 'static,
    ) -> std::sync::Arc<Self> {
        let asker = std::sync::Arc::new(Asker {
            out: std::sync::Mutex::new(out),
            waiting: Default::default(),
            next: Default::default(),
            remembered: Default::default(),
            gone: Default::default(),
        });
        let reader = asker.clone();
        std::thread::spawn(move || reader.read_answers(input));
        asker
    }

    /// The server's own stdout and stdin, when `DROIDC_SPAWNER_ASK` asks for it.
    pub fn from_env() -> Option<std::sync::Arc<Self>> {
        std::env::var_os(ASK_ENV)
            .filter(|v| !v.is_empty() && v != "0")
            .map(|_| {
                Asker::new(
                    Box::new(std::io::stdout()),
                    BufReader::new(std::io::stdin()),
                )
            })
    }

    fn read_answers(&self, input: impl BufRead) {
        use std::sync::atomic::Ordering;
        for line in input.lines().map_while(std::result::Result::ok) {
            let Ok(host) = serde_json::from_str::<HostLine>(&line) else {
                diagnostic(format_args!("warn: spawn-server: not an answer: {line:?}"));
                continue;
            };
            if host.forget {
                self.remembered.store(false, Ordering::SeqCst);
            }
            if let Some(a) = host.answer {
                let tx = self.waiting.lock().unwrap().remove(&a.id);
                if let Some(tx) = tx {
                    let _ = tx.send(if a.allow {
                        Verdict::Allow {
                            remember: a.remember,
                        }
                    } else {
                        Verdict::Deny
                    });
                }
            }
        }
        // The host stopped listening: nothing waiting now or later can be allowed.
        self.gone.store(true, Ordering::SeqCst);
        for (_, tx) in self.waiting.lock().unwrap().drain() {
            let _ = tx.send(Verdict::Nobody);
        }
    }

    fn emit(&self, line: &Ask) -> bool {
        let Ok(text) = serde_json::to_string(line) else {
            return false;
        };
        let mut out = self.out.lock().unwrap();
        writeln!(out, "{text}").and_then(|()| out.flush()).is_ok()
    }

    /// Waits for the host's answer to `req`: `Ok` to run it, `Err` with what to tell the caller.
    fn ask(
        &self,
        conn: &UnixStream,
        req: &Request,
        from: Option<&str>,
    ) -> std::result::Result<(), String> {
        use std::sync::atomic::Ordering;
        const NOBODY: &str = "nobody is there to allow it (Selkie is not listening)";
        if self.remembered.load(Ordering::SeqCst) {
            return Ok(());
        }
        if req.non_interactive {
            // `sudo -n`: no question, no waiting. Nothing is allowed yet, so say what sudo says.
            return Err("a password is required".into());
        }
        if self.gone.load(Ordering::SeqCst) {
            return Err(NOBODY.into());
        }
        let id = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        let (tx, rx) = std::sync::mpsc::channel();
        self.waiting.lock().unwrap().insert(id, tx);
        let asked = self.emit(&Ask::Ask {
            id,
            via: req.via.as_deref().unwrap_or("spawn"),
            argv: &req.argv,
            cwd: &req.cwd,
            from,
        });
        if !asked {
            self.waiting.lock().unwrap().remove(&id);
            return Err(NOBODY.into());
        }
        reply(
            conn,
            &Message::Waiting {
                waiting: "waiting for you to allow this in Selkie".into(),
            },
        );
        let mut partial = Vec::new();
        loop {
            let verdict = match rx.recv_timeout(std::time::Duration::from_millis(200)) {
                Ok(v) => v,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if !caller_gave_up(conn, &mut partial) {
                        continue;
                    }
                    self.waiting.lock().unwrap().remove(&id);
                    self.emit(&Ask::Settled {
                        id,
                        allowed: false,
                        by: "caller",
                    });
                    return Err("cancelled".into());
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Verdict::Nobody,
            };
            let (allowed, by) = match verdict {
                Verdict::Allow { remember } => {
                    if remember {
                        self.remembered.store(true, Ordering::SeqCst);
                    }
                    (true, "host")
                }
                Verdict::Deny => (false, "host"),
                Verdict::Nobody => (false, "nobody"),
            };
            self.emit(&Ask::Settled { id, allowed, by });
            return match (allowed, by) {
                (true, _) => Ok(()),
                (false, "nobody") => Err(NOBODY.into()),
                _ => Err("you did not allow this in Selkie".into()),
            };
        }
    }
}

/// Whether the caller hung up or sent a signal that gives up, while its command waits to be allowed.
/// Reads only what is already there; a partial line is kept in `partial` for the next call.
fn caller_gave_up(conn: &UnixStream, partial: &mut Vec<u8>) -> bool {
    loop {
        let mut b = 0u8;
        // SAFETY: one byte into a local, without blocking.
        let n = unsafe {
            libc::recv(
                conn.as_raw_fd(),
                (&mut b as *mut u8).cast(),
                1,
                libc::MSG_DONTWAIT,
            )
        };
        if n == 0 {
            return true; // the shim went
        }
        if n < 0 {
            let e = std::io::Error::last_os_error();
            match e.kind() {
                std::io::ErrorKind::WouldBlock => return false,
                std::io::ErrorKind::Interrupted => continue,
                _ => return true,
            }
        }
        if b != b'\n' {
            partial.push(b);
            if partial.len() > 4096 {
                partial.clear();
            }
            continue;
        }
        let line = std::mem::take(partial);
        if let Ok(Message::Signal { signal }) = serde_json::from_slice::<Message>(&line) {
            if GIVE_UP.contains(&signal) {
                return true;
            }
        }
    }
}

/// The name of the process that ran the shim (its parent's `comm`), for the host's question. The
/// guest controls it, so it is only ever shown as the guest's own word.
fn caller_name(sock: &UnixStream) -> Option<String> {
    let pid = rustix::net::sockopt::socket_peercred(sock.as_fd())
        .ok()?
        .pid
        .as_raw_nonzero()
        .get();
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // `pid (comm) state ppid ...`: comm may hold spaces and parentheses, so read after the last ')'.
    let ppid: u32 = stat
        .rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()?;
    let comm = std::fs::read_to_string(format!("/proc/{ppid}/comm")).ok()?;
    let comm: String = comm
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    (!comm.is_empty()).then_some(comm)
}

/// What a root command runs with: no variable `sudo` would drop and the fixed `PATH`, whatever
/// the shim sent, so the command the host saw is the one that runs.
fn harden(env: &mut BTreeMap<String, String>) {
    env.retain(|k, _| !UNSAFE_ENV.contains(&k.as_str()) && k != SOCKET_ENV);
    env.insert("PATH".into(), crate::status::DEFAULT_PATH.into());
}

fn abstract_addr(name: &str) -> Result<SocketAddrUnix> {
    SocketAddrUnix::new_abstract_name(name.as_bytes())
        .map_err(|e| Error::invalid(format!("socket name {name:?}: {e}")))
}

fn send_fds(sock: &UnixStream, line: &str, fds: &[BorrowedFd]) -> Result<()> {
    let timeout = sock.write_timeout().context("socket timeout")?;
    let started = std::time::Instant::now();
    let mut space =
        [std::mem::MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
    let mut buf = SendAncillaryBuffer::new(&mut space);
    buf.push(SendAncillaryMessage::ScmRights(fds));
    let bytes = format!("{line}\n");
    let mut sent = 0;
    while sent < bytes.len() {
        if let Some(timeout) = timeout {
            let remaining = timeout
                .checked_sub(started.elapsed())
                .filter(|remaining| !remaining.is_zero())
                .ok_or_else(|| Error::internal("spawner is not answering while sending request"))?;
            sock.set_write_timeout(Some(remaining))
                .context("socket timeout")?;
        }
        // The fds ride the first byte; later writes carry the rest of the line.
        let n = rustix::net::sendmsg(
            sock.as_fd(),
            &[std::io::IoSlice::new(&bytes.as_bytes()[sent..])],
            &mut buf,
            SendFlags::empty(),
        )
        .map_err(|e| {
            if timeout.is_some()
                && matches!(e, rustix::io::Errno::AGAIN | rustix::io::Errno::TIMEDOUT)
            {
                Error::internal("spawner is not answering while sending request")
            } else {
                Error::internal(format!("sendmsg: {e}"))
            }
        })?;
        sent += n;
        buf.clear();
    }
    Ok(())
}

/// Reads one line and the fds that came with it.
fn recv_with_fds(sock: &UnixStream) -> Result<(String, Vec<OwnedFd>)> {
    let mut space =
        [std::mem::MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
    let mut line = Vec::new();
    let mut fds = Vec::new();
    loop {
        let mut byte = [0u8; 1];
        let mut anc = RecvAncillaryBuffer::new(&mut space);
        let got = rustix::net::recvmsg(
            sock.as_fd(),
            &mut [std::io::IoSliceMut::new(&mut byte)],
            &mut anc,
            // Not inherited by other requests' children; a sandbox's are placed on purpose.
            RecvFlags::CMSG_CLOEXEC,
        )
        .map_err(|e| Error::internal(format!("recvmsg: {e}")))?;
        for m in anc.drain() {
            if let RecvAncillaryMessage::ScmRights(r) = m {
                fds.extend(r);
            }
        }
        if got.bytes == 0 {
            break; // the peer went
        }
        if byte[0] == b'\n' {
            break;
        }
        line.push(byte[0]);
        if line.len() > 16 << 20 {
            return Err(Error::invalid("request too long"));
        }
    }
    Ok((String::from_utf8_lossy(&line).into_owned(), fds))
}

fn reply(sock: &UnixStream, msg: &Message) {
    let mut w = sock;
    let line = serde_json::to_string(msg).unwrap_or_default();
    debug(format_args!("reply fd {}: {line}", sock.as_raw_fd()));
    let _ = writeln!(w, "{line}");
}

fn debug(message: std::fmt::Arguments<'_>) {
    if std::env::var_os(DEBUG_ENV).is_some_and(|v| !v.is_empty() && v != "0") {
        diagnostic(format_args!("debug: spawn-server: {message}"));
    }
}

fn diagnostic(message: std::fmt::Arguments<'_>) {
    // A host that stops draining stderr must not stop the accept loop or a reply.
    static LOG: std::sync::OnceLock<std::sync::mpsc::SyncSender<String>> =
        std::sync::OnceLock::new();
    let log = LOG.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<String>(64);
        std::thread::spawn(move || {
            for line in rx {
                eprintln!("{line}");
            }
        });
        tx
    });
    let _ = log.try_send(message.to_string());
}

/// The command to run for a request: the host's launcher, then the working directory, then the
/// environment, then the request's command. `/usr/bin/env -i` makes the request's environment the
/// child's exactly, while the launcher itself keeps the server's (`PROOT_LOADER` and the like).
fn child_argv(launcher: &[String], req: &Request) -> Vec<String> {
    let mut argv: Vec<String> = Vec::with_capacity(launcher.len() + req.env.len() + 6);
    // A `-w` in the launcher is the deployment's default; the request's working directory replaces it.
    let mut skip = false;
    for a in launcher {
        if skip {
            skip = false;
            continue;
        }
        if a == "-w" || a == "--pwd" || a == "--cwd" {
            skip = true;
            continue;
        }
        argv.push(a.clone());
    }
    let ifshim = crate::bwrap::Launcher::parse(launcher)
        .ok()
        .filter(|l| {
            l.binds
                .iter()
                .any(|(_, g)| g == crate::supervise::DEFAULT_IFSHIM)
                && l.to_host(crate::supervise::DEFAULT_IFSHIM).is_file()
        })
        .and_then(|l| guest_droidc(&l));
    if let Some(droidc) = &ifshim {
        argv.extend([
            "-b".into(),
            format!("{}:{}", droidc.display(), crate::bwrap::ENV_EXEC),
        ]);
    }
    argv.push("-w".into());
    argv.push(req.cwd.clone());
    // `env -i` makes the request's environment exact (the launcher keeps its own, e.g. PROOT_LOADER).
    // No `--`: env takes the first argument without `=` as the command, and a `--` after the
    // assignments would itself be taken as the command.
    argv.push("/usr/bin/env".into());
    argv.push("-i".into());
    for (k, v) in &req.env {
        argv.push(format!("{k}={v}"));
    }
    if ifshim.is_some() {
        argv.extend([
            crate::bwrap::ENV_EXEC.into(),
            "--ifshim".into(),
            "--".into(),
        ]);
    }
    argv.extend(req.argv.iter().cloned());
    argv
}

/// Reads the connecting process's uid, or `None` where the platform will not say.
fn peer_uid(sock: &UnixStream) -> Option<u32> {
    rustix::net::sockopt::socket_peercred(sock.as_fd())
        .ok()
        .map(|c| c.uid.as_raw())
}

/// Takes a sandbox off the server's list however its request ends.
struct Listed<'a>(&'a Sandboxes, u32);

impl Drop for Listed<'_> {
    fn drop(&mut self) {
        self.0.ended(self.1);
    }
}

/// Removes a sandbox's staging directory when the request ends.
struct Staging(std::path::PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn staging_dir() -> Result<Staging> {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let base = std::env::var_os("DROIDC_SANDBOX_DIR")
        .or_else(|| std::env::var_os("PROOT_TMP_DIR"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!(
        "droidc-sandbox-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).context(dir.display().to_string())?;
    Ok(Staging(dir))
}

/// The command for a `bwrap` request (a sibling proot over the sandbox's own root and binds), the
/// environment to start it with, and its staging directory.
fn sandbox_argv(
    launcher: &[String],
    req: &Request,
    sb: &crate::bwrap::Sandbox,
) -> Result<(Vec<String>, BTreeMap<String, String>, Staging)> {
    let l = crate::bwrap::Launcher::parse(launcher)?;
    let staging = staging_dir()?;
    // A bind may only resolve to what the guest itself sees.
    let mut allowed = vec![l.rootfs.clone()];
    allowed.extend(l.binds.iter().map(|(h, _)| h.clone()));
    let plan = crate::bwrap::plan(&l, &sb.ops, &staging.0, &allowed)?;
    let mut argv = plan.argv(&l, &req.cwd, sb.root);
    // proot passes its environment to the command: the request's, plus proot's own settings (which
    // the server has, as every proot it starts does). No `env -i` as for root commands: the sandbox
    // need not have `/usr/bin/env`. The request's loader variables are the guest's, for the guest's
    // linker: proot itself runs on the host and must not start with them (#46), so the guest droidc
    // sets them inside the sandbox (`bwrap::ENV_EXEC`).
    let (loader, rest): (BTreeMap<String, String>, BTreeMap<String, String>) = req
        .env
        .clone()
        .into_iter()
        .partition(|(k, _)| crate::bwrap::is_loader_var(k));
    let mut env: BTreeMap<String, String> = std::env::vars()
        .filter(|(k, _)| k.starts_with("PROOT_"))
        .collect();
    env.extend(rest);
    match (loader.is_empty(), guest_droidc(&l)) {
        (true, _) => argv.extend(req.argv.iter().cloned()),
        (false, Some(droidc)) => {
            // Before `-w cwd`, which ends the launcher part.
            let at = argv.len() - 2;
            argv.splice(
                at..at,
                [
                    "-b".to_string(),
                    format!("{}:{}", droidc.display(), crate::bwrap::ENV_EXEC),
                ],
            );
            argv.extend(crate::bwrap::env_exec_argv(&loader, &req.argv));
        }
        (false, None) => {
            let names: Vec<&str> = loader.keys().map(String::as_str).collect();
            diagnostic(format_args!(
                "droidc spawn-server: bwrap: no guest droidc in the launcher to set {} in the \
                 sandbox; started without them",
                names.join(", ")
            ));
            argv.extend(req.argv.iter().cloned());
        }
    }
    Ok((argv, env, staging))
}

/// The host path of the guest droidc: the launcher binds it at `/usr/bin/droidc` and over the shims.
fn guest_droidc(l: &crate::bwrap::Launcher) -> Option<std::path::PathBuf> {
    ["/usr/bin/droidc", crate::bwrap::SHIM]
        .iter()
        .find_map(|g| l.binds.iter().find(|(_, bg)| bg == g))
        .map(|(h, _)| h.clone())
        .filter(|h| h.is_file())
}

/// The `/.flatpak-info` a sandbox starts with: what the last file put there says. `None` when it has none,
/// or a bind brought one (Flatpak never does, and the server doesn't vouch for a file it wasn't given).
fn flatpak_info(ops: &[crate::bwrap::Op]) -> Option<Vec<u8>> {
    use crate::bwrap::{normalize, Op};
    let mut info = None;
    for op in ops {
        let (Op::Bind { dest, .. }
        | Op::Tmpfs { dest }
        | Op::Dir { dest }
        | Op::Symlink { dest, .. }
        | Op::Data { dest, .. }) = op;
        match (op, normalize(dest).as_deref()) {
            (Op::Data { data, .. }, Some("/.flatpak-info")) => info = Some(data.clone()),
            (Op::Bind { .. } | Op::Tmpfs { .. }, Some("/" | "/.flatpak-info")) => info = None,
            _ => {}
        }
    }
    info
}

/// `text` as a file nobody can change, whoever holds the descriptor.
fn sealed(text: &[u8]) -> std::io::Result<OwnedFd> {
    use rustix::fs::{fcntl_add_seals, memfd_create, MemfdFlags, SealFlags};
    let fd = memfd_create(
        "flatpak-info",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
    )?;
    let mut file = std::fs::File::from(fd);
    file.write_all(text)?;
    std::io::Seek::rewind(&mut file)?;
    fcntl_add_seals(
        &file,
        SealFlags::SEAL | SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE,
    )?;
    Ok(file.into())
}

/// The pid of the process that connected.
fn peer_pid(sock: &UnixStream) -> Option<u32> {
    let pid = rustix::net::sockopt::socket_peercred(sock.as_fd())
        .ok()?
        .pid
        .as_raw_nonzero()
        .get();
    u32::try_from(pid).ok()
}

/// Whether whoever connected is in a Flatpak's sandbox, or can't be shown not to be (it is gone already,
/// and another process has its connection). `proot`: whether that is this server's launcher.
fn in_flatpak(sandboxes: &Sandboxes, conn: &UnixStream, proot: bool) -> bool {
    let Some(pid) = peer_pid(conn) else {
        return true;
    };
    match sandboxes.owner(pid) {
        Owner::Sandbox(s) => s.flatpak_info.is_some(),
        Owner::Guest => {
            if proot {
                sandboxes.guest_asked(pid);
            }
            false
        }
        Owner::Unknown => true,
    }
}

/// Answers [`Identify`].
fn identify(sandboxes: &Sandboxes, conn: &UnixStream, pid: u32) -> Result<()> {
    let identity = match sandboxes.owner(pid) {
        Owner::Sandbox(s) => {
            if let Some(info) = &s.flatpak_info {
                let info = sealed(info).context("memfd")?;
                let line = serde_json::to_string(&Message::Identity {
                    identity: Identity::Flatpak,
                })
                .unwrap_or_default();
                return send_fds(conn, &line, &[info.as_fd()]);
            }
            Identity::Guest
        }
        Owner::Guest => Identity::Guest,
        Owner::Unknown => Identity::Unknown,
    };
    reply(conn, &Message::Identity { identity });
    Ok(())
}

fn run_request(
    launcher: &[String],
    sandboxes: &Sandboxes,
    sock: &UnixStream,
    req: &Request,
    fds: &[OwnedFd],
) -> Result<i32> {
    if req.argv.is_empty() {
        return Err(Error::invalid("no command"));
    }
    let extra = req.sandbox.as_ref().map_or(0, |sb| sb.fds.len());
    if fds.len() != 3 + extra {
        return Err(Error::invalid(format!(
            "expected stdin, stdout, stderr and {extra} more, got {} descriptor(s)",
            fds.len()
        )));
    }
    let (argv, env, _staging) = match &req.sandbox {
        None => (child_argv(launcher, req), None, None),
        Some(sb) => {
            if sb.fds.iter().any(|fd| *fd < 3) {
                return Err(Error::invalid("a sandbox descriptor below 3"));
            }
            let (argv, env, staging) = sandbox_argv(launcher, req, sb)?;
            // The spawner's own log: what a sandbox was started as, for when it fails.
            diagnostic(format_args!(
                "droidc spawn-server: bwrap: {}",
                argv.join(" ")
            ));
            (argv, Some(env), Some(staging))
        }
    };
    let (stdin, stdout, stderr) = (fds[0].as_raw_fd(), fds[1].as_raw_fd(), fds[2].as_raw_fd());
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    if let Some(env) = &env {
        cmd.env_clear().envs(env);
    }
    // A sandbox's descriptors, at the numbers the shim had them.
    let placed: Vec<(i32, i32)> = req.sandbox.as_ref().map_or_else(Vec::new, |sb| {
        fds[3..]
            .iter()
            .map(|f| f.as_raw_fd())
            .zip(sb.fds.iter().copied())
            .collect()
    });
    let mut high = vec![-1; placed.len()];
    // SAFETY: the child's own descriptors; `Stdio::from` would take ownership of ours.
    unsafe {
        cmd.stdin(Stdio::from_raw_fd(libc::dup(stdin)))
            .stdout(Stdio::from_raw_fd(libc::dup(stdout)))
            .stderr(Stdio::from_raw_fd(libc::dup(stderr)));
        // Its own process group, so a forwarded signal reaches the whole root command and not us.
        cmd.pre_exec(move || {
            let _ = rustix::process::setsid();
            // Out of the way first (a target may be another's source), then into place; dup2 leaves
            // the target open across exec. Only async-signal-safe calls, no allocation.
            for (i, (src, _)) in placed.iter().enumerate() {
                high[i] = libc::fcntl(*src, libc::F_DUPFD_CLOEXEC, 1000);
                if high[i] < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            for (i, (_, to)) in placed.iter().enumerate() {
                if libc::dup2(high[i], *to) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let sandboxed = req.sandbox.is_some();
    let proot = crate::bwrap::Launcher::parse(launcher).is_ok_and(|l| l.is_proot());
    let mut child = match &req.sandbox {
        None => cmd.spawn(),
        Some(sb) => {
            if !proot {
                // See `sandboxes.rs`: its orphans stay its descendants.
                // SAFETY: prctl is async-signal-safe and only sets a flag of the child's.
                unsafe {
                    cmd.pre_exec(|| {
                        rustix::process::set_child_subreaper(rustix::process::Pid::from_raw(1))?;
                        Ok(())
                    });
                }
            }
            let sandbox = crate::sandboxes::Sandbox {
                flatpak_info: flatpak_info(&sb.ops),
            };
            sandboxes.start(sandbox, || cmd.spawn().map(|c| (c.id(), c)))
        }
    }
    .context(&argv[0])?;
    let pid = child.id();
    let listed = sandboxed.then(|| Listed(sandboxes, pid));
    let first = if sandboxed && proot {
        crate::sandboxes::first_process(pid, || !matches!(child.try_wait(), Ok(None)))
    } else {
        None
    };
    reply(
        sock,
        &Message::Started {
            pid: first.unwrap_or(pid),
        },
    );
    let exited = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    // While it runs, the shim may send signals (it has the terminal, we do not).
    let signals = sock.try_clone().context("socket")?;
    let gone = exited.clone();
    std::thread::spawn(move || {
        for line in BufReader::new(signals)
            .lines()
            .map_while(std::result::Result::ok)
        {
            if let Ok(Message::Signal { signal }) = serde_json::from_str::<Message>(&line) {
                if (1..=31).contains(&signal) && !gone.load(std::sync::atomic::Ordering::SeqCst) {
                    // The child is a session leader: signal its group.
                    unsafe { libc::kill(-(pid as i32), signal) };
                }
            }
        }
        // The shim went. A sandbox goes with its bwrap, as it would with --die-with-parent.
        if sandboxed && !gone.load(std::sync::atomic::Ordering::SeqCst) {
            unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
        }
    });
    let st = child.wait().context("wait")?;
    exited.store(true, std::sync::atomic::Ordering::SeqCst);
    drop(listed);
    Ok(st
        .code()
        .or_else(|| st.signal().map(|s| 128 + s))
        .unwrap_or(1))
}

/// The launcher with its program found on the server's own `PATH`. A sandbox starts with the
/// request's environment, which may have no `PATH` at all (Flatpak starts bwrap with an empty one),
/// so a bare `proot` would otherwise not be found.
fn resolve_launcher(launcher: &[String]) -> Vec<String> {
    let mut out = launcher.to_vec();
    if let Some(prog) = out.first_mut() {
        if !prog.contains('/') {
            if let Some(found) =
                std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                    .map(|d| d.join(&*prog))
                    .find(|p| p.is_file())
            {
                *prog = found.to_string_lossy().into_owned();
            }
        }
    }
    out
}

/// `droidc spawn-server --socket NAME [--uid N] -- launcher...`: the host side. Serves one request per
/// connection, for as long as it runs. With `DROIDC_SPAWNER_ASK` set, it asks the host first (see
/// the module docs).
pub fn serve(name: &str, allow_uid: Option<u32>, launcher: &[String]) -> Result<i32> {
    serve_asking(name, allow_uid, launcher, Asker::from_env())
}

/// [`serve`], asking `asker` before each root command when there is one.
pub fn serve_asking(
    name: &str,
    allow_uid: Option<u32>,
    launcher: &[String],
    asker: Option<std::sync::Arc<Asker>>,
) -> Result<i32> {
    if launcher.is_empty() {
        return Err(Error::invalid(
            "spawn-server needs the launcher command after --",
        ));
    }
    // Close-on-exec: the commands it runs must not keep the name bound once the server stops.
    let sock = rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )
    .map_err(|e| Error::internal(format!("socket: {e}")))?;
    rustix::net::bind(&sock, &abstract_addr(name)?)
        .map_err(|e| Error::internal(format!("bind @{name}: {e}")))?;
    rustix::net::listen(&sock, 16).map_err(|e| Error::internal(format!("listen: {e}")))?;
    let listener = UnixListener::from(sock);
    let allow = allow_uid.unwrap_or_else(|| rustix::process::getuid().as_raw());
    let launcher = &resolve_launcher(launcher);
    let sandboxes = std::sync::Arc::new(Sandboxes::default());
    let proot = crate::bwrap::Launcher::parse(launcher).is_ok_and(|l| l.is_proot());
    diagnostic(format_args!(
        "droidc spawn-server: listening on @{name} for uid {allow}{}",
        if asker.is_some() {
            ", asking first"
        } else {
            ""
        }
    ));
    for conn in listener.incoming() {
        let conn = match conn {
            Ok(c) => c,
            Err(e) => {
                diagnostic(format_args!("warn: accept: {e}"));
                continue;
            }
        };
        debug(format_args!(
            "accepted connection on @{name}, fd {}",
            conn.as_raw_fd()
        ));
        let launcher = launcher.to_vec();
        let name = name.to_string();
        let asker = asker.clone();
        let sandboxes = sandboxes.clone();
        std::thread::spawn(move || {
            if let Some(uid) = peer_uid(&conn) {
                if uid != allow {
                    diagnostic(format_args!("warn: refused a request from uid {uid}"));
                    reply(
                        &conn,
                        &Message::Failed {
                            error: "not allowed".into(),
                        },
                    );
                    return;
                }
            }
            // Acknowledge before reading the request, host pipes, filesystem work or launching
            // can block. An empty Waiting is a liveness reply, not a prompt to the user.
            reply(
                &conn,
                &Message::Waiting {
                    waiting: String::new(),
                },
            );
            let (line, fds) = match recv_with_fds(&conn) {
                Ok(v) => v,
                Err(e) => {
                    diagnostic(format_args!("warn: {e}"));
                    reply(
                        &conn,
                        &Message::Failed {
                            error: e.to_string(),
                        },
                    );
                    return;
                }
            };
            if let Ok(q) = serde_json::from_str::<Identify>(&line) {
                if let Err(e) = identify(&sandboxes, &conn, q.identify) {
                    diagnostic(format_args!("warn: identify: {e}"));
                }
                return;
            }
            // A Flatpak can reach this socket too. What it asks for would run outside its sandbox: as
            // root, or in one that says it is another app.
            if in_flatpak(&sandboxes, &conn, proot) {
                diagnostic(format_args!(
                    "warn: refused a request from inside a Flatpak sandbox"
                ));
                reply(
                    &conn,
                    &Message::Failed {
                        error: "not available inside a Flatpak sandbox".into(),
                    },
                );
                return;
            }
            let parsed = serde_json::from_str::<Request>(&line)
                .map_err(|e| Error::invalid(format!("bad request: {e}")));
            let mut refused = None;
            let done = parsed.and_then(|mut req| {
                if req.sandbox.is_none() {
                    harden(&mut req.env);
                    req.env.insert(SOCKET_ENV.into(), name.clone());
                }
                // A sandbox runs as the caller: only root commands are asked about.
                if let (Some(asker), None) = (&asker, &req.sandbox) {
                    if let Err(why) = asker.ask(&conn, &req, caller_name(&conn).as_deref()) {
                        refused = Some(why);
                        return Ok(0);
                    }
                }
                run_request(&launcher, &sandboxes, &conn, &req, &fds)
            });
            if let Some(why) = refused {
                diagnostic(format_args!("droidc spawn-server: not run: {why}"));
                reply(&conn, &Message::Refused { refused: why });
                return;
            }
            match done {
                Ok(status) => reply(&conn, &Message::Done { status }),
                Err(e) => {
                    diagnostic(format_args!("warn: {e}"));
                    reply(
                        &conn,
                        &Message::Failed {
                            error: e.to_string(),
                        },
                    );
                }
            }
        });
    }
    Ok(0)
}

/// The environment a root command gets: the caller's, without what `sudo` drops, and with root's own
/// `HOME`, `USER` and `LOGNAME`. `DROIDC_SPAWNER` stays: a root Flatpak runs its install triggers
/// under the bwrap shim, which needs the spawner too.
fn root_env() -> BTreeMap<String, String> {
    root_env_from(std::env::vars())
}

/// [`root_env`] from `vars` (tests pass their own rather than change the process's environment,
/// which every child that another test spawns meanwhile would inherit).
fn root_env_from(vars: impl Iterator<Item = (String, String)>) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = vars
        .filter(|(k, _)| !UNSAFE_ENV.contains(&k.as_str()))
        .collect();
    if let Some(user) = env.get("USER").cloned() {
        env.insert("SUDO_USER".into(), user);
    }
    env.insert("HOME".into(), "/root".into());
    env.insert("USER".into(), "root".into());
    env.insert("LOGNAME".into(), "root".into());
    env.insert("PATH".into(), crate::status::DEFAULT_PATH.into());
    env
}

/// What the shim's own argv means.
#[derive(Debug, PartialEq, Eq)]
struct ShimArgs {
    /// The root command to run (empty for `sudo -v`, which has nothing to do here).
    argv: Vec<String>,
    /// `sudo -n` / `--non-interactive`: fail rather than wait for the host's approval.
    non_interactive: bool,
}

/// `sudo`'s single-letter flags that take no value and are accepted here, so they may be combined
/// (`-nE`). Not `-l`: it lists what sudo allows, which nothing here does, and a script that asks with
/// `-nl` must not get a root shell.
const SUDO_FLAGS: &str = "EHiknv";
/// `sudo`'s single-letter options that take a value, which may follow in the same word (`-uroot`).
const SUDO_VALUE_FLAGS: &str = "pu";

/// Splits a combined short-option word of `sudo` (`-nE`, `-nuroot`) into the words it stands for
/// (`-n`, `-E`; `-n`, `-u`, `root`), as getopt does. `None` when `word` is not such a cluster; an
/// unsupported letter is an error rather than being dropped.
fn split_sudo_cluster(word: &str) -> Option<Result<Vec<String>>> {
    let letters = word.strip_prefix('-')?;
    if letters.starts_with('-') || letters.chars().count() < 2 {
        return None;
    }
    let mut out = Vec::new();
    for (at, c) in letters.char_indices() {
        if SUDO_FLAGS.contains(c) {
            out.push(format!("-{c}"));
        } else if SUDO_VALUE_FLAGS.contains(c) {
            out.push(format!("-{c}"));
            let value = &letters[at + c.len_utf8()..];
            if !value.is_empty() {
                out.push(value.to_string());
            }
            break;
        } else {
            return Some(Err(Error::invalid(format!(
                "sudo: -{c} is not supported here"
            ))));
        }
    }
    Some(Ok(out))
}

/// What the shim's own argv means. `sudo`'s options are accepted where they make sense here and
/// refused where they would quietly do something else.
fn parse_shim(name: &str, args: &[String]) -> Result<ShimArgs> {
    let mut rest: std::collections::VecDeque<String> = args.iter().cloned().collect();
    let mut cmd: Vec<String> = Vec::new();
    let mut login = false;
    let mut non_interactive = false;
    let mut validate = false;
    while let Some(a) = rest.pop_front() {
        if name == "sudo" {
            if let Some(words) = split_sudo_cluster(&a) {
                for w in words?.into_iter().rev() {
                    rest.push_front(w);
                }
                continue;
            }
        }
        match a.as_str() {
            "-" | "-l" | "--login" if name != "pkexec" => login = true,
            "-i" if name == "sudo" => login = true,
            "-n" | "--non-interactive" => {
                // Only sudo has it; the other shims have always ignored it.
                non_interactive |= name == "sudo";
            }
            "-E" | "--preserve-env" | "-H" | "--set-home" | "-k" | "-p" | "--" => {
                if a == "-p" {
                    rest.pop_front();
                }
                if a == "--" {
                    cmd.extend(rest.drain(..));
                    break;
                }
            }
            "-c" if name == "su" => {
                cmd = vec!["/bin/sh".into(), "-c".into()];
                cmd.extend(rest.drain(..));
                break;
            }
            "-u" | "--user" => {
                let who = rest.pop_front().unwrap_or_default();
                if who != "root" && who != "0" {
                    return Err(Error::invalid(format!(
                        "{name}: only root is available here, not {who:?}"
                    )));
                }
            }
            "root" | "0" if name == "su" && cmd.is_empty() => {}
            // Not the end: an `-n` may follow (`-vn`).
            "-v" | "--validate" => validate = true,
            a if a.starts_with('-') => {
                return Err(Error::invalid(format!("{name}: {a} is not supported here")))
            }
            _ => {
                cmd.push(a);
                cmd.extend(rest.drain(..));
                break;
            }
        }
    }
    let argv = if validate && non_interactive {
        // "May I, without asking?": whether a command that does nothing may run.
        vec!["true".into()]
    } else if validate {
        // There are no credentials to refresh.
        Vec::new()
    } else if cmd.is_empty() {
        // Interactive root shell, as `sudo -i` and `su` give.
        vec!["/bin/bash".into(), "-l".into()]
    } else if login {
        vec!["/bin/bash".into(), "-lc".into(), cmd.join(" ")]
    } else {
        cmd
    };
    Ok(ShimArgs {
        argv,
        non_interactive,
    })
}

/// `droidc spawn -- cmd...`, and the `sudo`/`su`/`pkexec` shims (same binary, named by `argv[0]`):
/// asks the host to run `cmd` as root in this container and exits with its status.
pub fn client(name: &str, args: &[String]) -> Result<i32> {
    let ShimArgs {
        argv,
        non_interactive,
    } = parse_shim(name, args)?;
    if argv.is_empty() {
        return Ok(0); // `sudo -v`
    }
    let req = Request {
        argv,
        cwd: std::env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "/".into()),
        env: root_env(),
        sandbox: None,
        via: Some(name.into()),
        non_interactive,
    };
    request(name, &req, &[], |_| {})
}

/// The spawner's socket name: `$DROIDC_SPAWNER`, else the nearest ancestor's. Flatpak starts
/// bubblewrap with an empty environment, so the bwrap shim finds it in the flatpak that started it.
fn spawner_socket() -> Option<std::ffi::OsString> {
    if let Some(v) = std::env::var_os(SOCKET_ENV).filter(|v| !v.is_empty()) {
        return Some(v);
    }
    let mut pid = std::os::unix::process::parent_id();
    for _ in 0..16 {
        if pid <= 1 {
            break;
        }
        if let Some(v) = environ_var(&format!("/proc/{pid}/environ"), SOCKET_ENV) {
            return Some(v);
        }
        pid = parent_of(pid)?;
    }
    None
}

/// `key`'s non-empty value in a `/proc/PID/environ` file, if it can be read.
fn environ_var(path: &str, key: &str) -> Option<std::ffi::OsString> {
    use std::os::unix::ffi::OsStringExt;
    let data = std::fs::read(path).ok()?;
    let prefix = format!("{key}=");
    data.split(|b| *b == 0)
        .find_map(|e| e.strip_prefix(prefix.as_bytes()))
        .filter(|v| !v.is_empty())
        .map(|v| std::ffi::OsString::from_vec(v.to_vec()))
}

/// The parent pid in `/proc/PID/stat` (the field after the state, past the command's last `)`).
fn parent_of(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat[stat.rfind(')')? + 1..]
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// Sends `req` with our stdin, stdout, stderr and `extra` descriptors, forwards terminal signals, and
/// returns the command's status. `started` gets a sandbox's pid when the server reports it.
pub fn request(
    name: &str,
    req: &Request,
    extra: &[i32],
    mut started: impl FnMut(u32),
) -> Result<i32> {
    let Some(socket) = spawner_socket() else {
        return Err(Error::not_found(format!(
            "{name} needs droidc's spawner, which this session does not have ({SOCKET_ENV} is unset)"
        )));
    };
    let name_str = socket.to_string_lossy().into_owned();
    // Close-on-exec: nothing the shim might exec should hold its connection to the server.
    let sock = rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )
    .map_err(|e| Error::internal(format!("socket: {e}")))?;
    rustix::net::connect(&sock, &abstract_addr(&name_str)?)
        .map_err(|e| Error::internal(format!("connect @{name_str}: {e}")))?;
    let stream = UnixStream::from(sock);
    let signals = forward_signals();
    let line = serde_json::to_string(req).map_err(|e| Error::internal(e.to_string()))?;
    // SAFETY: borrowing our own descriptors for the duration of the send.
    let fds: Vec<BorrowedFd> = [0, 1, 2]
        .iter()
        .chain(extra)
        .map(|fd| unsafe { BorrowedFd::borrow_raw(*fd) })
        .collect();
    let timeout = std::time::Duration::from_millis(
        std::env::var(TIMEOUT_ENV)
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(15_000),
    );
    let sent = std::time::Instant::now();
    stream
        .set_write_timeout(Some(timeout))
        .context("socket timeout")?;
    send_fds(&stream, &line, &fds).context(format!("{name}: spawner on @{name_str}"))?;
    let tick = std::time::Duration::from_millis(100);
    stream
        .set_read_timeout(Some(tick))
        .context("socket timeout")?;
    stream
        .set_write_timeout(Some(tick))
        .context("socket timeout")?;
    let mut answered = false;
    let mut pending = Vec::new();
    let mut input = &stream;
    loop {
        if !answered && sent.elapsed() >= timeout {
            return Err(Error::internal(format!(
                "{name}: spawner on @{name_str} is not answering"
            )));
        }
        signals.forward(&stream)?;
        // Read chunks rather than lines: a partial line must not extend the first-reply deadline.
        let mut bytes = [0; 4096];
        match input.read(&mut bytes) {
            Ok(0) => break,
            Ok(n) => pending.extend_from_slice(&bytes[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) => return Err(Error::internal(format!("{name}: socket: {e}"))),
        }
        while let Some(end) = pending.iter().position(|b| *b == b'\n') {
            let line: Vec<_> = pending.drain(..=end).collect();
            let Ok(message) = serde_json::from_slice::<Message>(&line) else {
                continue;
            };
            if matches!(message, Message::Signal { .. }) {
                continue;
            }
            answered = true;
            match message {
                Message::Done { status } => return Ok(status),
                Message::Failed { error } => {
                    return Err(Error::internal(format!("{name}: {error}")))
                }
                Message::Started { pid } => {
                    signals.started();
                    started(pid);
                }
                Message::Waiting { waiting } if !waiting.is_empty() => {
                    eprintln!("{name}: {waiting}")
                }
                // Refused, as `sudo` refuses: status 1 and why.
                Message::Refused { refused } => {
                    eprintln!("{name}: {refused}");
                    return Ok(1);
                }
                _ => {}
            }
        }
    }
    Err(Error::internal(format!(
        "{name}: the spawner closed the connection"
    )))
}

/// Terminal signals reach the shim, not the root command (the host started it). Forward them.
static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static SEEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static CAUGHT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

struct ForwardSignals {
    previous: [libc::sighandler_t; GIVE_UP.len()],
}

impl ForwardSignals {
    fn started(&self) {
        STARTED.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn forward(&self, stream: &UnixStream) -> Result<()> {
        let caught = CAUGHT.swap(0, std::sync::atomic::Ordering::SeqCst);
        for sig in GIVE_UP {
            if caught & (1 << sig) != 0 {
                let mut out = stream;
                let line = serde_json::to_string(&Message::Signal { signal: sig })
                    .map_err(|e| Error::internal(e.to_string()))?;
                writeln!(out, "{line}").context("forward signal")?;
            }
        }
        Ok(())
    }
}

impl Drop for ForwardSignals {
    fn drop(&mut self) {
        for (sig, previous) in GIVE_UP.into_iter().zip(self.previous) {
            // SAFETY: restore the disposition that was installed before this request.
            unsafe { libc::signal(sig, previous) };
        }
    }
}

fn forward_signals() -> ForwardSignals {
    use std::sync::atomic::Ordering;
    extern "C" fn catch(sig: libc::c_int) {
        let bit = 1 << sig;
        if !STARTED.load(Ordering::SeqCst) || SEEN.fetch_or(bit, Ordering::SeqCst) & bit != 0 {
            // SAFETY: _exit is async-signal-safe; even a blocked socket write cannot swallow this.
            unsafe { libc::_exit(128 + sig) };
        }
        CAUGHT.fetch_or(bit, Ordering::SeqCst);
    }
    STARTED.store(false, Ordering::SeqCst);
    SEEN.store(0, Ordering::SeqCst);
    CAUGHT.store(0, Ordering::SeqCst);
    let handler: extern "C" fn(libc::c_int) = catch;
    let previous = GIVE_UP.map(|sig| {
        // SAFETY: the handler only uses atomics and _exit.
        unsafe { libc::signal(sig, handler as usize as libc::sighandler_t) }
    });
    ForwardSignals { previous }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(argv: &[&str]) -> Request {
        Request {
            argv: argv.iter().map(|s| s.to_string()).collect(),
            cwd: "/tmp".into(),
            env: BTreeMap::from([("A".to_string(), "b".to_string())]),
            sandbox: None,
            via: None,
            non_interactive: false,
        }
    }

    fn response(stream: &UnixStream) -> serde_json::Value {
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        loop {
            let mut line = String::new();
            // Do not read ahead: callers may read another reply with a new reader.
            BufReader::with_capacity(1, stream)
                .read_line(&mut line)
                .unwrap();
            let message: serde_json::Value = serde_json::from_str(&line).unwrap();
            if message["waiting"] != "" {
                return message;
            }
        }
    }

    fn finished(stream: &UnixStream) -> serde_json::Value {
        let started = response(stream);
        assert!(started["pid"].as_u64().unwrap() > 0, "{started}");
        response(stream)
    }

    #[test]
    fn spawn_client_helper() {
        let Some(mode) = std::env::var_os("DROIDC_SPAWN_TEST_CLIENT") else {
            return;
        };
        let mut request_data = req(&["true"]);
        if mode == "large" {
            request_data.env.insert("LARGE".into(), "x".repeat(1 << 20));
        } else if mode == "debug" {
            let line = "x".repeat(8192);
            for _ in 0..100 {
                debug(format_args!("{line}"));
            }
            // Exercise the sandbox launch diagnostic too, not just debug's enqueue path.
            let (server, _client) = UnixStream::pair().unwrap();
            let null = std::fs::File::open("/dev/null").unwrap();
            let fds: Vec<OwnedFd> = (0..3).map(|_| null.try_clone().unwrap().into()).collect();
            let mut sandbox = req(&["true"]);
            sandbox.sandbox = Some(crate::bwrap::Sandbox {
                ops: vec![],
                fds: vec![],
                root: false,
            });
            assert_eq!(
                run_request(
                    &["/bin/true".into(), "-r".into(), "/".into()],
                    &Sandboxes::default(),
                    &server,
                    &sandbox,
                    &fds,
                )
                .unwrap(),
                0
            );
        }
        let result = request("spawn", &request_data, &[], |_| {
            if let Some(path) = std::env::var_os("DROIDC_SPAWN_TEST_STARTED") {
                std::fs::write(path, "").unwrap();
            }
        });
        match result {
            Ok(status) => std::process::exit(status),
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
    }

    struct TestClient(std::process::Child);

    impl TestClient {
        fn status(&mut self) -> i32 {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            loop {
                if let Some(status) = self.0.try_wait().unwrap() {
                    return status.code().unwrap();
                }
                assert!(std::time::Instant::now() < deadline, "client hung");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }

        fn wait(&mut self) -> (i32, String) {
            let status = self.status();
            let mut error = String::new();
            self.0
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut error)
                .unwrap();
            (status, error)
        }
    }

    impl Drop for TestClient {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn fake_server(
        timeout_ms: u64,
        started: Option<&std::path::Path>,
        mode: &str,
    ) -> (String, UnixStream, TestClient) {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "droidc-silent-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        );
        let sock = rustix::net::socket(AddressFamily::UNIX, SocketType::STREAM, None).unwrap();
        rustix::net::bind(&sock, &abstract_addr(&name).unwrap()).unwrap();
        rustix::net::listen(&sock, 1).unwrap();
        let listener = UnixListener::from(sock);
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "spawn::tests::spawn_client_helper",
                "--nocapture",
            ])
            .env("DROIDC_SPAWN_TEST_CLIENT", mode)
            .env(DEBUG_ENV, "1")
            .env(SOCKET_ENV, &name)
            .env(TIMEOUT_ENV, timeout_ms.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if let Some(path) = started {
            command.env("DROIDC_SPAWN_TEST_STARTED", path);
        }
        let client = TestClient(command.spawn().unwrap());
        listener.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "client did not connect"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(e) => panic!("{e}"),
            }
        };
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        if mode != "large" {
            let (line, fds) = recv_with_fds(&stream).unwrap();
            assert!(serde_json::from_str::<Request>(&line).is_ok());
            assert_eq!(fds.len(), 3);
        }
        (name, stream, client)
    }

    #[test]
    fn terminal_signals_exit_before_started_even_while_waiting_for_approval() {
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for waiting in [false, true] {
            for sig in GIVE_UP {
                let (_, stream, mut client) = fake_server(5_000, None, "1");
                if waiting {
                    reply(
                        &stream,
                        &Message::Waiting {
                            waiting: "waiting for approval".into(),
                        },
                    );
                }
                // SAFETY: only the isolated helper process is signalled.
                assert_eq!(unsafe { libc::kill(client.0.id() as i32, sig) }, 0);
                assert_eq!(client.wait().0, 128 + sig);
            }
        }
    }

    #[test]
    fn a_silent_or_partial_reply_hits_the_first_reply_deadline() {
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for bytes in [
            b"".as_slice(),
            b"{\"waiting\":",
            b"{\"signal\":15}\n",
            b"not json\n",
        ] {
            let (name, mut stream, mut client) = fake_server(200, None, "1");
            stream.write_all(bytes).unwrap();
            let (status, error) = client.wait();
            assert_eq!(status, 1);
            assert!(error.contains("not answering"), "{error}");
            assert!(error.contains(&format!("@{name}")), "{error}");
        }
    }

    #[test]
    fn a_server_that_never_reads_cannot_block_request_transmission() {
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (name, stream, mut client) = fake_server(200, None, "large");
        let status = client.status();
        // Unread SCM_RIGHTS holds the child's stderr open until the server socket is closed.
        drop(stream);
        let (_, error) = client.wait();
        assert_eq!(status, 1);
        assert!(error.contains("not answering"), "{error}");
        assert!(error.contains(&format!("@{name}")), "{error}");
    }

    #[test]
    fn debug_logging_does_not_block_when_stderr_is_not_drained() {
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // The helper fills its stderr pipe before connecting; we drain it only after it exits.
        let (_, stream, mut client) = fake_server(5_000, None, "debug");
        reply(&stream, &Message::Done { status: 0 });
        assert_eq!(client.wait().0, 0);
    }

    #[test]
    fn waiting_disables_the_deadline_without_needing_a_host_answer() {
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (_, stream, mut client) = fake_server(200, None, "1");
        reply(
            &stream,
            &Message::Waiting {
                waiting: String::new(),
            },
        );
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(client.0.try_wait().unwrap().is_none());
        reply(&stream, &Message::Done { status: 7 });
        assert_eq!(client.wait().0, 7);
    }

    #[test]
    fn after_started_the_first_signal_is_forwarded_and_the_second_exits() {
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("started");
        let (_, stream, mut client) = fake_server(5_000, Some(&marker), "1");
        reply(&stream, &Message::Started { pid: 123 });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !marker.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "Started was not received"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT] {
            // Each kind gets one forwarded signal, independently of the others.
            assert_eq!(unsafe { libc::kill(client.0.id() as i32, sig) }, 0);
            assert_eq!(response(&stream)["signal"], sig);
            assert!(client.0.try_wait().unwrap().is_none());
        }
        assert_eq!(
            unsafe { libc::kill(client.0.id() as i32, libc::SIGTERM) },
            0
        );
        assert_eq!(client.wait().0, 128 + libc::SIGTERM);
    }

    #[test]
    fn the_launchers_working_directory_is_replaced_and_the_environment_is_exact() {
        let launcher: Vec<String> = ["proot", "-0", "-r", "/rootfs", "-w", "/root"]
            .map(String::from)
            .to_vec();
        assert_eq!(
            child_argv(&launcher, &req(&["id", "-u"])),
            [
                "proot",
                "-0",
                "-r",
                "/rootfs",
                "-w",
                "/tmp",
                "/usr/bin/env",
                "-i",
                "A=b",
                "id",
                "-u"
            ]
        );
    }

    #[test]
    fn root_preloads_are_restored_only_inside_the_guest_from_server_binds() {
        let rootfs = tempfile::tempdir().unwrap();
        let droidc = tempfile::NamedTempFile::new().unwrap();
        let shim = tempfile::NamedTempFile::new().unwrap();
        let mut launcher = vec![
            "proot".into(),
            "-0".into(),
            "-r".into(),
            rootfs.path().display().to_string(),
            "-b".into(),
            format!("{}:/usr/bin/droidc", droidc.path().display()),
        ];
        let mut r = req(&["id", "-u"]);
        r.env.insert("LD_PRELOAD".into(), "/tmp/evil.so".into());
        r.env.insert("LD_AUDIT".into(), "/tmp/audit.so".into());
        harden(&mut r.env);
        assert!(!child_argv(&launcher, &r).iter().any(|a| a == "--ifshim"));
        launcher.extend([
            "-b".into(),
            format!(
                "{}:{}",
                shim.path().display(),
                crate::supervise::DEFAULT_IFSHIM
            ),
        ]);
        let argv = child_argv(&launcher, &r);
        let bind = format!("{}:{}", droidc.path().display(), crate::bwrap::ENV_EXEC);
        let b = argv.iter().position(|a| a == &bind).unwrap();
        let w = argv.iter().position(|a| a == "-w").unwrap();
        assert!(argv[b - 1] == "-b" && b < w, "{argv:?}");
        assert_eq!(
            argv[w + 2..],
            [
                "/usr/bin/env",
                "-i",
                "A=b",
                "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
                crate::bwrap::ENV_EXEC,
                "--ifshim",
                "--",
                "id",
                "-u",
            ]
        );
        assert!(!argv.iter().any(|a| a.starts_with("LD_")));
        // A missing shim or guest binary must not add an exec step that cannot run.
        std::fs::remove_file(shim.path()).unwrap();
        assert!(!child_argv(&launcher, &r).iter().any(|a| a == "--ifshim"));
        std::fs::write(shim.path(), []).unwrap();
        std::fs::remove_file(droidc.path()).unwrap();
        assert!(!child_argv(&launcher, &r).iter().any(|a| a == "--ifshim"));
    }

    #[test]
    fn shim_arguments_become_a_command() {
        let p = |name: &str, args: &[&str]| {
            parse_shim(
                name,
                &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            )
            .map(|parsed| parsed.argv)
        };
        assert_eq!(
            p("sudo", &["dnf", "install", "-y", "git"]).unwrap(),
            ["dnf", "install", "-y", "git"]
        );
        assert_eq!(p("sudo", &["--", "-weird"]).unwrap(), ["-weird"]);
        assert_eq!(p("sudo", &["-u", "root", "id"]).unwrap(), ["id"]);
        assert_eq!(p("sudo", &[]).unwrap(), ["/bin/bash", "-l"]);
        assert_eq!(p("su", &["-"]).unwrap(), ["/bin/bash", "-l"]);
        assert_eq!(
            p("su", &["root", "-c", "id"]).unwrap(),
            ["/bin/sh", "-c", "id"]
        );
        assert_eq!(
            p("sudo", &["-i", "id"]).unwrap(),
            ["/bin/bash", "-lc", "id"]
        );
        assert_eq!(p("sudo", &["-v"]).unwrap(), Vec::<String>::new());
        assert_eq!(p("sudo", &["-E", "id"]).unwrap(), ["id"]);
        assert!(p("sudo", &["-u", "alice", "id"]).is_err());
        assert!(p("sudo", &["--askpass", "id"]).is_err());
    }

    #[test]
    fn sudo_n_is_non_interactive_however_it_is_spelled() {
        let p = |name: &str, args: &[&str]| {
            parse_shim(
                name,
                &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            )
        };
        let ni = |name: &str, args: &[&str]| p(name, args).unwrap().non_interactive;
        assert!(!ni("sudo", &["true"]));
        assert!(ni("sudo", &["-n", "true"]));
        assert!(ni("sudo", &["--non-interactive", "true"]));
        assert!(ni("sudo", &["-E", "-n", "true"]));
        // Combined short flags, as getopt reads them.
        assert!(ni("sudo", &["-nE", "true"]));
        assert!(ni("sudo", &["-En", "true"]));
        assert!(ni("sudo", &["-nH", "-E", "true"]));
        assert_eq!(p("sudo", &["-nE", "id"]).unwrap().argv, ["id"]);
        assert_eq!(p("sudo", &["-nu", "root", "id"]).unwrap().argv, ["id"]);
        assert_eq!(p("sudo", &["-nuroot", "id"]).unwrap().argv, ["id"]);
        assert!(ni("sudo", &["-nuroot", "id"]));
        assert!(p("sudo", &["-nu", "alice", "id"]).is_err());
        assert!(p("sudo", &["-nS", "id"]).is_err());
        assert!(p("sudo", &["-nl"]).is_err());
        assert_eq!(
            p("sudo", &["-ni", "id"]).unwrap(),
            ShimArgs {
                argv: vec!["/bin/bash".into(), "-lc".into(), "id".into()],
                non_interactive: true,
            }
        );
        // `-n` that belongs to the command, or follows `--`, is not sudo's.
        assert!(!ni("sudo", &["head", "-n", "1", "f"]));
        assert!(!ni("sudo", &["--", "-n"]));
        assert_eq!(p("sudo", &["--", "-n"]).unwrap().argv, ["-n"]);
        assert!(!ni("sudo", &["id", "-nE"]));
        // `sudo -nv` must not say yes before anything is allowed; a plain `-v` has nothing to do.
        for args in [
            &["-nv"][..],
            &["-vn"],
            &["-n", "-v"],
            &["-v", "-n"],
            &["--validate", "--non-interactive"],
        ] {
            assert_eq!(
                p("sudo", args).unwrap(),
                ShimArgs {
                    argv: vec!["true".into()],
                    non_interactive: true,
                },
                "{args:?}"
            );
        }
        assert_eq!(p("sudo", &["-v"]).unwrap().argv, Vec::<String>::new());
        // The other shims have no such option.
        assert!(!ni("su", &["-n", "-c", "id"]));
        assert!(!ni("pkexec", &["-n", "id"]));
    }

    #[test]
    fn a_request_says_non_interactive_only_when_it_is() {
        let mut r = req(&["true"]);
        assert!(!serde_json::to_string(&r)
            .unwrap()
            .contains("non_interactive"));
        let old: Request = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert!(!old.non_interactive);
        r.non_interactive = true;
        let line = serde_json::to_string(&r).unwrap();
        assert!(line.contains(r#""non_interactive":true"#));
        assert!(
            serde_json::from_str::<Request>(&line)
                .unwrap()
                .non_interactive
        );
    }

    #[test]
    fn the_spawner_is_found_in_an_ancestor_environment() {
        let me = std::process::id();
        assert_eq!(parent_of(me), Some(std::os::unix::process::parent_id()));
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("environ");
        std::fs::write(
            &f,
            b"A=1\0DROIDC_SPAWNERX=no\0DROIDC_SPAWNER=droidc-box\0B=2\0",
        )
        .unwrap();
        assert_eq!(
            environ_var(f.to_str().unwrap(), SOCKET_ENV),
            Some("droidc-box".into())
        );
        std::fs::write(&f, b"A=1\0DROIDC_SPAWNER=\0").unwrap();
        assert_eq!(environ_var(f.to_str().unwrap(), SOCKET_ENV), None);
    }

    #[test]
    fn the_launcher_is_found_on_the_servers_path() {
        let sh = resolve_launcher(&["sh".to_string(), "-c".to_string()]);
        assert!(sh[0].starts_with('/') && sh[0].ends_with("/sh"), "{sh:?}");
        assert_eq!(sh[1], "-c");
        let abs = vec!["/opt/proot".to_string()];
        assert_eq!(resolve_launcher(&abs), abs);
        let missing = vec!["droidc-no-such-launcher".to_string()];
        assert_eq!(resolve_launcher(&missing), missing);
    }

    #[test]
    fn the_root_environment_drops_what_sudo_drops() {
        let vars = [
            ("LD_PRELOAD", "/x.so"),
            ("USER", "selkie"),
            (SOCKET_ENV, "droidc-test"),
        ];
        let env = root_env_from(vars.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        assert!(!env.contains_key("LD_PRELOAD"));
        assert_eq!(env[SOCKET_ENV], "droidc-test");
        assert_eq!(env["USER"], "root");
        assert_eq!(env["SUDO_USER"], "selkie");
        assert_eq!(env["HOME"], "/root");
    }

    /// A server with `/bin/sh -c 'exec "$@"' --` for a launcher: it runs the command where proot would
    /// enter the container, so the whole round trip (fds, environment, status) can be tested here.
    #[test]
    fn a_request_runs_on_the_shims_own_descriptors() {
        // supervise's tests reap any child (waitpid(-1)); hold their lock so the commands run here
        // are ours to wait for.
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let name = format!("droidc-spawn-test-{}", std::process::id());
        // Stands in for proot: consumes the `-w DIR` child_argv inserts, then runs the rest.
        let launcher: Vec<String> = [
            "/bin/sh",
            "-c",
            "d=; while [ \"$1\" = -w ]; do d=$2; shift 2; done; [ -n \"$d\" ] && cd \"$d\"; exec \"$@\"",
            "--",
        ]
        .map(String::from)
        .to_vec();
        let serving = {
            let (name, launcher) = (name.clone(), launcher.clone());
            std::thread::spawn(move || serve(&name, None, &launcher))
        };
        // The socket is bound by the time a connection succeeds.
        let connect = || -> Option<UnixStream> {
            let sock = rustix::net::socket(AddressFamily::UNIX, SocketType::STREAM, None).unwrap();
            rustix::net::connect(&sock, &abstract_addr(&name).unwrap())
                .ok()
                .map(|()| UnixStream::from(sock))
        };
        let mut stream = None;
        for _ in 0..100 {
            if let Some(s) = connect() {
                stream = Some(s);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let stream = stream.expect("the server bound its socket");

        let out = tempfile::NamedTempFile::new().unwrap();
        let r = Request {
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "echo \"$A $PWD $(id -u 2>/dev/null) [$LD_PRELOAD] [$DROIDC_SPAWNER]\"; exit 3"
                    .into(),
            ],
            cwd: "/tmp".into(),
            env: BTreeMap::from([
                ("A".to_string(), "hello".to_string()),
                ("LD_PRELOAD".to_string(), "/tmp/evil.so".to_string()),
                (SOCKET_ENV.to_string(), "wrong-socket".to_string()),
            ]),
            sandbox: None,
            via: None,
            non_interactive: false,
        };
        let line = serde_json::to_string(&r).unwrap();
        let null = std::fs::File::open("/dev/null").unwrap();
        send_fds(
            &stream,
            &line,
            &[null.as_fd(), out.as_file().as_fd(), out.as_file().as_fd()],
        )
        .unwrap();
        assert_eq!(finished(&stream)["status"], 3);
        let mut written = String::new();
        std::fs::File::open(out.path())
            .unwrap()
            .read_to_string(&mut written)
            .unwrap();
        assert!(
            written.starts_with("hello /tmp"),
            "the request's environment and directory, got {written:?}"
        );
        assert!(
            written.trim().ends_with(&format!("[] [{name}]")),
            "{written:?}"
        );
        drop(stream);
        assert!(!serving.is_finished(), "the server serves more requests");
        let mut malformed = connect().unwrap();
        malformed.write_all(b"not json\n").unwrap();
        let failed = response(&malformed);
        assert!(
            failed["error"].as_str().unwrap().contains("bad request"),
            "{failed}"
        );
    }

    /// A command the server runs must not inherit its listener: once the server stops, a leaked
    /// listener keeps the name bound with nobody accepting, and the next server can't bind it.
    #[test]
    fn a_command_does_not_inherit_the_listener() {
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let name = format!("droidc-spawn-cloexec-test-{}", std::process::id());
        let launcher: Vec<String> = [
            "/bin/sh",
            "-c",
            "while [ \"$1\" = -w ]; do shift 2; done; exec \"$@\"",
            "--",
        ]
        .map(String::from)
        .to_vec();
        {
            let (name, launcher) = (name.clone(), launcher.clone());
            std::thread::spawn(move || serve(&name, None, &launcher));
        }
        let stream = (0..100)
            .find_map(|_| {
                let sock =
                    rustix::net::socket(AddressFamily::UNIX, SocketType::STREAM, None).unwrap();
                if rustix::net::connect(&sock, &abstract_addr(&name).unwrap()).is_ok() {
                    return Some(UnixStream::from(sock));
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
                None
            })
            .expect("the server bound its socket");
        let out = tempfile::NamedTempFile::new().unwrap();
        let r = Request {
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                // The glob lists the descriptor the shell read the directory with, closed by now:
                // a link that fails is only fine when it has vanished.
                "s=0; for f in /proc/$$/fd/*; do readlink \"$f\" || [ ! -e \"$f\" ] || s=1; done; exit $s"
                    .into(),
            ],
            cwd: "/tmp".into(),
            env: BTreeMap::new(),
            sandbox: None,
            via: None,
            non_interactive: false,
        };
        let null = std::fs::File::open("/dev/null").unwrap();
        send_fds(
            &stream,
            &serde_json::to_string(&r).unwrap(),
            &[null.as_fd(), out.as_file().as_fd(), out.as_file().as_fd()],
        )
        .unwrap();
        assert_eq!(finished(&stream)["status"], 0);
        let held = std::fs::read_to_string(out.path()).unwrap();
        assert!(
            held.lines().any(|l| std::path::Path::new(l) == out.path()),
            "the command listed its own stdout: {held}"
        );
        // The sockets bound to the name (the listener and its connections), by inode.
        let bound: Vec<String> = std::fs::read_to_string("/proc/net/unix")
            .unwrap()
            .lines()
            .filter(|l| l.split_whitespace().nth(7) == Some(&format!("@{name}")))
            .filter_map(|l| l.split_whitespace().nth(6).map(|i| format!("socket:[{i}]")))
            .collect();
        assert!(!bound.is_empty(), "the listener shows in /proc/net/unix");
        for line in held.lines() {
            assert!(
                !bound.iter().any(|b| b == line),
                "the command holds the server's {line}: {held}"
            );
        }
    }

    /// With an asker, a root command waits for the host: allowed, refused, given up by the caller,
    /// remembered, forgotten, and refused once nobody listens. Asked commands get the fixed `PATH`.
    #[test]
    fn root_commands_wait_for_the_hosts_answer() {
        // supervise's tests reap any child (waitpid(-1)); hold their lock so the commands run here
        // are ours to wait for.
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let name = format!("droidc-spawn-ask-test-{}", std::process::id());
        let launcher: Vec<String> = [
            "/bin/sh",
            "-c",
            "d=; while [ \"$1\" = -w ]; do d=$2; shift 2; done; [ -n \"$d\" ] && cd \"$d\"; exec \"$@\"",
            "--",
        ]
        .map(String::from)
        .to_vec();
        let (q_w, q_r) = UnixStream::pair().unwrap();
        let (a_w, a_r) = UnixStream::pair().unwrap();
        let asker = Asker::new(Box::new(q_w), BufReader::new(a_r));
        {
            let (name, launcher) = (name.clone(), launcher.clone());
            std::thread::spawn(move || serve_asking(&name, None, &launcher, Some(asker)));
        }
        let mut questions = BufReader::new(q_r);
        let mut answers = a_w;
        let next_question = |q: &mut BufReader<UnixStream>| -> serde_json::Value {
            let mut l = String::new();
            q.read_line(&mut l).unwrap();
            serde_json::from_str(&l).unwrap()
        };
        let connect = || -> UnixStream {
            for _ in 0..100 {
                let sock =
                    rustix::net::socket(AddressFamily::UNIX, SocketType::STREAM, None).unwrap();
                if rustix::net::connect(&sock, &abstract_addr(&name).unwrap()).is_ok() {
                    return UnixStream::from(sock);
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            panic!("the server never bound its socket");
        };
        // Sends a sudo request that prints its PATH and LD_PRELOAD; returns the stream and its output.
        let send_with = |non_interactive: bool| -> (UnixStream, tempfile::NamedTempFile) {
            let stream = connect();
            let out = tempfile::NamedTempFile::new().unwrap();
            let r = Request {
                argv: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "echo \"ran $PATH [$LD_PRELOAD]\"; exit 5".into(),
                ],
                cwd: "/tmp".into(),
                env: BTreeMap::from([
                    ("PATH".to_string(), "/tmp/evil".to_string()),
                    ("LD_PRELOAD".to_string(), "/tmp/evil.so".to_string()),
                ]),
                sandbox: None,
                via: Some("sudo".into()),
                non_interactive,
            };
            let null = std::fs::File::open("/dev/null").unwrap();
            send_fds(
                &stream,
                &serde_json::to_string(&r).unwrap(),
                &[null.as_fd(), out.as_file().as_fd(), out.as_file().as_fd()],
            )
            .unwrap();
            (stream, out)
        };
        let send = || send_with(false);
        let reply_of = response;
        let output = |f: &tempfile::NamedTempFile| std::fs::read_to_string(f.path()).unwrap();
        let mut answer = |line: String| writeln!(answers, "{line}").unwrap();

        // Allowed: the shim hears it waits, the host gets the question, the command runs hardened.
        let (s1, o1) = send();
        assert!(reply_of(&s1)["waiting"].is_string());
        let q = next_question(&mut questions);
        assert_eq!(q["ask"]["id"], 1);
        assert_eq!(q["ask"]["via"], "sudo");
        assert_eq!(q["ask"]["cwd"], "/tmp");
        assert_eq!(q["ask"]["argv"][0], "/bin/sh");
        assert_eq!(output(&o1), "", "nothing runs before the answer");
        answer(r#"{"answer":{"id":1,"allow":true}}"#.into());
        assert_eq!(finished(&s1)["status"], 5);
        assert_eq!(
            next_question(&mut questions)["settled"],
            serde_json::json!({"id": 1, "allowed": true, "by": "host"})
        );
        assert_eq!(
            output(&o1).trim(),
            format!("ran {} []", crate::status::DEFAULT_PATH)
        );

        // Refused: nothing runs, the shim is told why.
        let (s2, o2) = send();
        assert!(reply_of(&s2)["waiting"].is_string());
        assert_eq!(next_question(&mut questions)["ask"]["id"], 2);
        answer(r#"{"answer":{"id":2,"allow":false}}"#.into());
        assert!(reply_of(&s2)["refused"].is_string());
        assert_eq!(next_question(&mut questions)["settled"]["by"], "host");
        assert_eq!(output(&o2), "");

        // `sudo -n` with nothing allowed: refused at once, with no question to the host (the next
        // question below is still number 3) and nothing run.
        let (sn, on) = send_with(true);
        assert_eq!(reply_of(&sn)["refused"], "a password is required");
        assert_eq!(output(&on), "");

        // Ctrl-C while it waits: the question is withdrawn.
        let (s3, _o3) = send();
        assert!(reply_of(&s3)["waiting"].is_string());
        assert_eq!(next_question(&mut questions)["ask"]["id"], 3);
        writeln!(&s3, r#"{{"signal":{}}}"#, libc::SIGINT).unwrap();
        assert_eq!(
            next_question(&mut questions)["settled"],
            serde_json::json!({"id": 3, "allowed": false, "by": "caller"})
        );

        // The shim going away withdraws it too.
        let (s4, _o4) = send();
        assert!(reply_of(&s4)["waiting"].is_string());
        assert_eq!(next_question(&mut questions)["ask"]["id"], 4);
        drop(s4);
        assert_eq!(next_question(&mut questions)["settled"]["by"], "caller");

        // Remembered: the next one runs without a question.
        let (s5, _o5) = send();
        assert!(reply_of(&s5)["waiting"].is_string());
        assert_eq!(next_question(&mut questions)["ask"]["id"], 5);
        answer(r#"{"answer":{"id":5,"allow":true,"remember":true}}"#.into());
        assert_eq!(finished(&s5)["status"], 5);
        assert_eq!(next_question(&mut questions)["settled"]["allowed"], true);
        let (s6, o6) = send();
        assert_eq!(finished(&s6)["status"], 5);
        assert!(output(&o6).starts_with("ran "));

        // `sudo -n` under a remembered grant runs, silently.
        let (s6n, o6n) = send_with(true);
        assert_eq!(finished(&s6n)["status"], 5);
        assert!(output(&o6n).starts_with("ran "));

        // Forgotten: it asks again, and `sudo -n` fails again without asking.
        answer(r#"{"forget":true}"#.into());
        std::thread::sleep(std::time::Duration::from_millis(100));
        let (s6f, o6f) = send_with(true);
        assert_eq!(reply_of(&s6f)["refused"], "a password is required");
        assert_eq!(output(&o6f), "");
        let (s7, _o7) = send();
        assert!(reply_of(&s7)["waiting"].is_string());
        assert_eq!(next_question(&mut questions)["ask"]["id"], 6);

        // The host stops listening: what waits is refused, and so is what comes later.
        drop(answers);
        assert!(reply_of(&s7)["refused"].is_string());
        assert_eq!(next_question(&mut questions)["settled"]["by"], "nobody");
        let (s8, o8) = send();
        assert!(reply_of(&s8)["refused"].is_string());
        assert_eq!(output(&o8), "");
    }

    /// The guest's loader variables never reach the host's proot: the guest droidc, bound into the
    /// sandbox, sets them for the command (#46).
    #[test]
    fn a_sandbox_keeps_loader_variables_off_proot() {
        use crate::bwrap::{Sandbox, ENV_EXEC};
        let rootfs = tempfile::tempdir().unwrap();
        let droidc = tempfile::NamedTempFile::new().unwrap();
        let bind = format!("{}:/usr/bin/droidc", droidc.path().display());
        let launcher: Vec<String> = ["proot", "-r", &rootfs.path().display().to_string()]
            .into_iter()
            .map(String::from)
            .chain(["-b".into(), bind])
            .collect();
        let sb = Sandbox {
            ops: vec![],
            fds: vec![],
            root: false,
        };
        let mut r = req(&["sh", "-c", "true"]);
        r.env = BTreeMap::from([
            (
                "LD_PRELOAD".to_string(),
                "/usr/lib/droidc/ifshim.so".to_string(),
            ),
            ("LD_LIBRARY_PATH".to_string(), String::new()),
            ("FOO".to_string(), "bar".to_string()),
        ]);
        let (argv, env, _staging) = sandbox_argv(&launcher, &r, &sb).unwrap();
        assert!(!env.keys().any(|k| k.starts_with("LD_")), "{env:?}");
        assert_eq!(env.get("FOO").map(String::as_str), Some("bar"));
        let exec_bind = format!("{}:{ENV_EXEC}", droidc.path().display());
        let b = argv.iter().position(|a| *a == exec_bind).expect("bound");
        let w = argv.iter().position(|a| a == "-w").unwrap();
        assert!(argv[b - 1] == "-b" && b < w, "{argv:?}");
        assert_eq!(
            argv[w + 2..],
            [
                ENV_EXEC,
                "LD_LIBRARY_PATH=",
                "LD_PRELOAD=/usr/lib/droidc/ifshim.so",
                "--",
                "sh",
                "-c",
                "true"
            ]
        );
        // Without loader variables the command is started as it was, with no step before it.
        r.env.retain(|k, _| !k.starts_with("LD_"));
        let (argv, _, _s) = sandbox_argv(&launcher, &r, &sb).unwrap();
        assert!(!argv.iter().any(|a| a.contains(ENV_EXEC)));
        assert_eq!(argv[argv.len() - 3..], ["sh", "-c", "true"]);
        // A launcher without the guest droidc drops them rather than hand them to proot.
        r.env.insert("LD_PRELOAD".into(), "/x.so".into());
        let (argv, env, _s) = sandbox_argv(&launcher[..3], &r, &sb).unwrap();
        assert!(!env.contains_key("LD_PRELOAD"));
        assert!(!argv.iter().any(|a| a.contains(ENV_EXEC)));
    }

    /// Android storage the host bound into the guest (droidc#78) reaches a Flatpak sandbox, as
    /// `--filesystem=xdg-download` asks, through the launcher's own bind; a symlink in that storage
    /// can't take a sandbox bind anywhere the guest doesn't see.
    #[test]
    fn storage_binds_reach_a_sandbox_and_stay_inside_it() {
        let d = tempfile::tempdir().unwrap();
        let d = std::fs::canonicalize(d.path()).unwrap();
        let rootfs = d.join("rootfs");
        let android = d.join("storage/emulated/0");
        let secret = d.join("secret");
        for p in [&rootfs, &android.join("Download"), &secret] {
            std::fs::create_dir_all(p).unwrap();
        }
        std::os::unix::fs::symlink(&secret, android.join("Escape")).unwrap();
        let vol = "/run/media/root/Internal storage";
        let launcher: Vec<String> = [
            "proot".to_string(),
            "-r".into(),
            rootfs.display().to_string(),
            "-b".into(),
            format!("{}:{vol}", android.display()),
        ]
        .into();
        let sandbox = |src: &str| crate::bwrap::Sandbox {
            ops: vec![crate::bwrap::Op::Bind {
                src: src.into(),
                dest: format!("{vol}/Download"),
            }],
            fds: vec![],
            root: false,
        };
        let r = req(&["true"]);
        let (argv, _, _s) =
            sandbox_argv(&launcher, &r, &sandbox(&format!("{vol}/Download"))).unwrap();
        let want = format!("{}:{vol}/Download", android.join("Download").display());
        assert!(
            argv.windows(2).any(|w| w[0] == "-b" && w[1] == want),
            "{argv:?}"
        );
        let Err(err) = sandbox_argv(&launcher, &r, &sandbox(&format!("{vol}/Escape"))) else {
            panic!("a symlink out of the storage was bound");
        };
        assert!(err.to_string().contains("outside the guest"), "{err}");
    }

    /// A `bwrap` request through a real proot, where one is installed: the sandbox's root, binds, data
    /// files and descriptors, and its staging directory is gone afterwards.
    #[test]
    fn a_sandbox_request_runs_under_proot() {
        // supervise's tests reap any child (waitpid(-1)); hold their lock so the commands run here
        // are ours to wait for.
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        use crate::bwrap::{Op, Sandbox};
        let Some(proot) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|d| d.join("proot"))
            .find(|p| p.is_file())
        else {
            eprintln!("skipping: no proot");
            return;
        };
        let staging = tempfile::tempdir().unwrap();
        std::env::set_var("DROIDC_SANDBOX_DIR", staging.path());
        // proot 5.4's seccomp acceleration misses path translation on recent kernels (Ubuntu 26.04
        // runners): the tracee then sees the host's root, not the sandbox's. The server passes
        // PROOT_* on to the proot it starts, as Selkie's own settings are passed.
        std::env::set_var("PROOT_NO_SECCOMP", "1");
        let name = format!("droidc-sandbox-test-{}", std::process::id());
        // The launcher by a name found only on the server's PATH, and a request with no
        // environment, as Flatpak sends: the server must find the launcher on its own PATH.
        let bin = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&proot, bin.path().join("droidc-test-proot")).unwrap();
        std::env::set_var(
            "PATH",
            std::env::join_paths(std::iter::once(bin.path().to_path_buf()).chain(
                std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
            ))
            .unwrap(),
        );
        let launcher: Vec<String> = [
            "droidc-test-proot",
            "-0",
            "-r",
            "/",
            "-b",
            "/proc",
            "-b",
            "/dev",
            "-w",
            "/",
        ]
        .map(String::from)
        .to_vec();
        let (q_w, _questions) = UnixStream::pair().unwrap();
        let (_answers, a_r) = UnixStream::pair().unwrap();
        let asker = Asker::new(Box::new(q_w), BufReader::new(a_r));
        {
            let (name, launcher) = (name.clone(), launcher.clone());
            std::thread::spawn(move || serve_asking(&name, None, &launcher, Some(asker)));
        }
        let mut stream = None;
        for _ in 0..100 {
            let sock = rustix::net::socket(AddressFamily::UNIX, SocketType::STREAM, None).unwrap();
            if rustix::net::connect(&sock, &abstract_addr(&name).unwrap()).is_ok() {
                stream = Some(UnixStream::from(sock));
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let waiting = stream.expect("the server bound its socket");
        let null = std::fs::File::open("/dev/null").unwrap();
        send_fds(
            &waiting,
            &serde_json::to_string(&req(&["true"])).unwrap(),
            &[null.as_fd(), null.as_fd(), null.as_fd()],
        )
        .unwrap();
        assert!(response(&waiting)["waiting"].is_string());
        // A root command waiting on the user must not hold up a bwrap request or a malformed line.
        let sock = rustix::net::socket(AddressFamily::UNIX, SocketType::STREAM, None).unwrap();
        rustix::net::connect(&sock, &abstract_addr(&name).unwrap()).unwrap();
        let mut malformed = UnixStream::from(sock);
        malformed.write_all(b"not json\n").unwrap();
        assert!(response(&malformed)["error"].is_string());
        let sock = rustix::net::socket(AddressFamily::UNIX, SocketType::STREAM, None).unwrap();
        rustix::net::connect(&sock, &abstract_addr(&name).unwrap()).unwrap();
        let stream = UnixStream::from(sock);
        let bind = |p: &str| Op::Bind {
            src: p.into(),
            dest: p.into(),
        };
        let mut ops: Vec<Op> = ["/usr", "/etc"].iter().map(|p| bind(p)).collect();
        for l in ["bin", "lib", "lib64", "sbin"] {
            if std::path::Path::new(&format!("/usr/{l}")).exists() {
                ops.push(Op::Symlink {
                    target: format!("usr/{l}"),
                    dest: format!("/{l}"),
                });
            }
        }
        ops.extend([
            bind("/proc"),
            Op::Tmpfs {
                dest: "/tmp".into(),
            },
            Op::Data {
                dest: "/hello".into(),
                data: b"data\n".to_vec(),
            },
        ]);
        let r = Request {
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                // Shell builtins only: some hosts' coreutils (uutils, one multicall binary) refuse
                // to run under proot with the host as the rootfs.
                "read -r a </hello; read -r b <&9; set -- /tmp/*; [ -e \"$1\" ] && n=1 || n=0; \
                 [ -e /home ] && h=home || h=no-home; echo \"$a $b $n $h $PATH\"; exit 4"
                    .into(),
            ],
            cwd: "/".into(),
            env: BTreeMap::new(),
            sandbox: Some(Sandbox {
                ops,
                fds: vec![9],
                root: false,
            }),
            via: None,
            non_interactive: false,
        };
        let out = tempfile::NamedTempFile::new().unwrap();
        let extra = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(extra.path(), "fd nine\n").unwrap();
        let extra_r = std::fs::File::open(extra.path()).unwrap();
        let null = std::fs::File::open("/dev/null").unwrap();
        send_fds(
            &stream,
            &serde_json::to_string(&r).unwrap(),
            &[
                null.as_fd(),
                out.as_file().as_fd(),
                out.as_file().as_fd(),
                extra_r.as_fd(),
            ],
        )
        .unwrap();
        let done = finished(&stream);
        let written = std::fs::read_to_string(out.path()).unwrap();
        assert_eq!(done["status"], 4, "{done} {written}");
        // The shell sets a default PATH of its own when it is given none.
        assert!(
            written.starts_with("data fd nine 0 no-home "),
            "{written:?}"
        );
        assert_eq!(std::fs::read_dir(staging.path()).unwrap().count(), 0);
    }
}
