//! Which sandbox a process is in, for the programs in the guest that have to know (#344).
//!
//! Flatpak's portals learn who calls them from the kernel: they open `/proc/PID/root/.flatpak-info`,
//! which bubblewrap put in the app's root, where the app can't change it. A sandbox under proot has no
//! root of its own that the kernel knows: `/proc/PID/root` is the host's, and the portals took every
//! Flatpak for a program outside one.
//!
//! The spawn-server started every sandbox (`spawn.rs`), so it knows. It keeps, for each one that runs,
//! the process it started and the `.flatpak-info` its `bwrap` was given, and answers who a pid is:
//!
//! - Under proot, by the process's tracer. The kernel names it (`TracerPid`), a program can't change it,
//!   and every process of a sandbox has that sandbox's proot. Nothing the program says is used.
//! - Under the direct launcher, which traces nothing, by its ancestors and their session. The first
//!   process of a sandbox adopts the ones whose parent went (`PR_SET_CHILD_SUBREAPER`), so they stay
//!   its descendants for as long as it runs.
//!
//! The text is the server's own copy. The file in the sandbox is writable there (proot has no read-only
//! binds), so an app could write another's name into it.
//!
//! In a guest under proot every process has a tracer. One without has lost it (its proot was killed), and
//! can't be told apart from a sandbox's: the answer is that nobody knows, and the portals refuse it. That
//! the guest is under proot shows when something in it asks for a sandbox (`Sandboxes::guest_asked`): the
//! guests of this repository's tests are containers, where nothing has a tracer. It is not so where the
//! server starts the direct launcher: there Selkie runs the desktop under proot and terminals without, so
//! a process without a tracer is nothing unusual, and the server never asks.
//!
//! `crates/procshim` asks, in the portals' processes. This is as strong as the sandbox is: it runs with
//! the same uid as everything else in the guest (see `bwrap.rs`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// One sandbox that runs.
#[derive(Debug, PartialEq, Eq)]
pub struct Sandbox {
    /// What its `/.flatpak-info` said when it started; `None` for a sandbox that isn't Flatpak's.
    pub flatpak_info: Option<Vec<u8>>,
}

/// Who a process is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Owner {
    Sandbox(Arc<Sandbox>),
    /// The guest itself, outside any sandbox.
    Guest,
    /// It is gone, or nothing says where it belongs.
    Unknown,
}

/// The sandboxes one spawn-server runs.
#[derive(Debug, Default)]
pub struct Sandboxes {
    /// By the process the server started for each: a proot, or under the direct launcher the sandbox's
    /// first program.
    running: Mutex<HashMap<u32, Arc<Sandbox>>>,
    /// The guest's own processes have a tracer.
    traced: AtomicBool,
}

/// What the kernel says of a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Process {
    parent: u32,
    session: u32,
    tracer: u32,
}

/// `/proc/PID/stat`'s parent and session: the fields after the state, past the last `)` (the name
/// before it can hold anything).
fn parse_stat(stat: &str) -> Option<(u32, u32)> {
    let mut fields = stat[stat.rfind(')')? + 1..].split_whitespace().skip(1);
    let parent = fields.next()?.parse().ok()?;
    let session = fields.nth(1)?.parse().ok()?;
    Some((parent, session))
}

/// `TracerPid` in `/proc/PID/status`. Only the first line of that name counts, and no line before it can
/// be forged: `Name:` is escaped by the kernel.
fn parse_tracer(status: &str) -> Option<u32> {
    status
        .lines()
        .find_map(|l| l.strip_prefix("TracerPid:"))?
        .trim()
        .parse()
        .ok()
}

fn read_process(pid: u32) -> Option<Process> {
    let (parent, session) = parse_stat(&read_lossy(&format!("/proc/{pid}/stat"))?)?;
    let tracer = parse_tracer(&read_lossy(&format!("/proc/{pid}/status"))?)?;
    Some(Process {
        parent,
        session,
        tracer,
    })
}

/// A program can name itself in any bytes.
fn read_lossy(path: &str) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

impl Sandboxes {
    /// Starts a sandbox and records it under the pid `start` returns. Questions wait meanwhile, so none
    /// can come between a sandbox's first instruction and its record.
    pub fn start<T, E>(
        &self,
        sandbox: Sandbox,
        start: impl FnOnce() -> Result<(u32, T), E>,
    ) -> Result<T, E> {
        let mut running = self.lock();
        let (pid, value) = start()?;
        running.insert(pid, Arc::new(sandbox));
        Ok(value)
    }

    pub fn ended(&self, pid: u32) {
        self.lock().remove(&pid);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u32, Arc<Sandbox>>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The guest's own process `pid` asked for something.
    pub fn guest_asked(&self, pid: u32) {
        self.guest_asked_from(&read_process, pid, std::process::id());
    }

    /// A root command (`sudo`) has a tracer too, a proot that `server` started: that one says nothing of
    /// the rest of the guest.
    fn guest_asked_from(&self, process: &dyn Fn(u32) -> Option<Process>, pid: u32, server: u32) {
        let mut at = match process(pid) {
            Some(p) if p.tracer != 0 => p.tracer,
            _ => return,
        };
        for _ in 0..256 {
            if at == server {
                return;
            }
            match process(at) {
                Some(p) if p.parent > 1 => at = p.parent,
                _ => break,
            }
        }
        self.traced.store(true, Ordering::SeqCst);
    }

    pub fn owner(&self, pid: u32) -> Owner {
        self.owner_from(&read_process, pid)
    }

    fn owner_from(&self, process: &dyn Fn(u32) -> Option<Process>, pid: u32) -> Owner {
        let running = self.lock();
        let Some(first) = process(pid) else {
            return Owner::Unknown;
        };
        let mut at = (pid, first);
        // Far more generations than a real process has; a bound, as the tree changes while we read.
        for _ in 0..256 {
            let (pid, p) = at;
            if let Some(s) = [p.tracer, pid, p.session]
                .iter()
                .find_map(|id| running.get(id))
            {
                return Owner::Sandbox(s.clone());
            }
            match process(p.parent) {
                Some(parent) if p.parent > 1 => at = (p.parent, parent),
                _ => break,
            }
        }
        if first.tracer == 0 && self.traced.load(Ordering::SeqCst) {
            return Owner::Unknown;
        }
        Owner::Guest
    }
}

/// The process proot `tracer` started: the sandbox's first, whose end ends the sandbox. bubblewrap reports
/// such a pid as `child-pid`, and `flatpak kill` kills it; to kill the proot instead would leave its
/// tracees running with no root of their own. `None` once `ended` says that proot went first.
pub fn first_process(tracer: u32, mut ended: impl FnMut() -> bool) -> Option<u32> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if let Some(pid) = traced_child(tracer) {
            return Some(pid);
        }
        if ended() || std::time::Instant::now() > deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

fn traced_child(tracer: u32) -> Option<u32> {
    let ours =
        |pid: &u32| read_process(*pid).is_some_and(|p| p.parent == tracer && p.tracer == tracer);
    // Not every kernel has this list (`CONFIG_PROC_CHILDREN`).
    if let Some(children) = read_lossy(&format!("/proc/{tracer}/task/{tracer}/children")) {
        return children
            .split_whitespace()
            .filter_map(|pid| pid.parse().ok())
            .find(ours);
    }
    std::fs::read_dir("/proc")
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .find(ours)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROOT: u32 = 100;
    const DIRECT: u32 = 200;

    fn sandboxes() -> Sandboxes {
        let s = Sandboxes::default();
        for (pid, name) in [
            (PROOT, "org.example.Traced"),
            (DIRECT, "org.example.Direct"),
        ] {
            let sandbox = Sandbox {
                flatpak_info: Some(name.into()),
            };
            s.start(sandbox, || Ok::<_, ()>((pid, ()))).unwrap();
        }
        s
    }

    fn name(owner: Owner) -> String {
        match owner {
            Owner::Sandbox(s) => String::from_utf8(s.flatpak_info.clone().unwrap()).unwrap(),
            other => format!("{other:?}"),
        }
    }

    /// `(pid, parent, session, tracer)`.
    fn who(table: &[(u32, u32, u32, u32)], pid: u32, traced: bool) -> String {
        let process = |pid: u32| {
            table.iter().find(|p| p.0 == pid).map(|p| Process {
                parent: p.1,
                session: p.2,
                tracer: p.3,
            })
        };
        let s = sandboxes();
        s.traced.store(traced, Ordering::SeqCst);
        name(s.owner_from(&process, pid))
    }

    #[test]
    fn a_traced_process_is_its_tracers_whatever_its_parent_and_session_are() {
        let table = [
            (60, 1, 60, 10), // a program in the session, under the session's proot
            (101, PROOT, 100, PROOT),
            (102, 1, 102, PROOT), // double-forked, in a session of its own
        ];
        assert_eq!(who(&table, 101, true), "org.example.Traced");
        assert_eq!(who(&table, 102, true), "org.example.Traced");
        assert_eq!(who(&table, 60, true), "Guest");
        assert_eq!(who(&table, 999, true), "Unknown");
    }

    #[test]
    fn a_process_that_lost_its_tracer_is_not_taken_for_the_guest() {
        let table = [(70, 1, 70, 0)];
        assert_eq!(who(&table, 70, true), "Unknown");
        // Where nothing in the guest is traced, that says nothing.
        assert_eq!(who(&table, 70, false), "Guest");
    }

    #[test]
    fn a_root_commands_tracer_does_not_make_the_guest_a_traced_one() {
        const SERVER: u32 = 50;
        let process = |pid: u32| {
            let (parent, tracer) = match pid {
                10 => (5, 0),      // the guest's own proot
                60 => (10, 10),    // and a program in it
                80 => (SERVER, 0), // the proot of a root command
                81 => (80, 80),
                _ => return None,
            };
            Some(Process {
                parent,
                session: 5,
                tracer,
            })
        };
        let s = sandboxes();
        s.guest_asked_from(&process, 81, SERVER);
        assert!(!s.traced.load(Ordering::SeqCst));
        s.guest_asked_from(&process, 60, SERVER);
        assert!(s.traced.load(Ordering::SeqCst));
    }

    #[test]
    fn without_a_tracer_ancestors_and_their_session_tell() {
        let table = [
            (DIRECT, 9, DIRECT, 0),
            (201, DIRECT, DIRECT, 0),
            (202, 201, 202, 0), // a session of its own, below one that is the sandbox's
            (203, 1, DIRECT, 0),
            (204, 9, 204, 0),
            (9, 1, 9, 0),
        ];
        for pid in [DIRECT, 201, 202, 203] {
            assert_eq!(who(&table, pid, false), "org.example.Direct", "{pid}");
        }
        assert_eq!(who(&table, 204, false), "Guest");
    }

    #[test]
    fn a_sandbox_that_ended_owns_nothing() {
        let s = sandboxes();
        s.ended(PROOT);
        let process = |_| {
            Some(Process {
                parent: 1,
                session: 5,
                tracer: PROOT,
            })
        };
        assert_eq!(s.owner_from(&process, 101), Owner::Guest);
    }

    #[test]
    fn reads_what_the_kernel_writes() {
        // A process may call itself anything.
        assert_eq!(
            parse_stat("12 (a) R 1 (b) S 7 12 8 0 -1 4194304"),
            Some((7, 8))
        );
        assert_eq!(
            parse_tracer("Name:\tTracerPid:\\n9\nUmask:\t0022\nTracerPid:\t31\nUid:\t0"),
            Some(31)
        );
        let me = read_process(std::process::id()).unwrap();
        assert_eq!(me.parent, std::os::unix::process::parent_id());
        assert_eq!(read_process(u32::MAX), None);
    }
}
