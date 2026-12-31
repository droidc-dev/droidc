//! Process accounting for the fake cgroup tree (`crates/cgshim`).
//!
//! `systemd --user` runs on a plain directory that pretends to be cgroup2. The kernel would keep
//! `cgroup.procs` and `cgroup.events` current; here nothing does, so a transient scope or a
//! forking service never looks finished and `KillMode=control-group` has nothing to kill. This
//! helper reproduces the three behaviours systemd relies on:
//!
//! * membership: pids systemd appends to a `cgroup.procs` are owned by that directory (a later
//!   append elsewhere moves them, like the kernel), their children inherit it, and orphans that were
//!   re-parented to us are matched to a directory by the `INVOCATION_ID` systemd put in their
//!   environment, which survives double forks and `setsid`;
//! * `populated`: `cgroup.events` flips between `populated 1` and `populated 0`, written in place so
//!   systemd's inotify watch fires, for the directory and all its ancestors;
//! * `cgroup.kill`: writing `1` kills everything owned below that directory.
//!
//! It polls `/proc`: simple and enough for a desktop session's few hundred processes. Limits: a
//! daemon that clears its environment *and* double forks escapes (the same hole as with any
//! process-group scheme), and `cgroup.procs` is rewritten by rename, so an append racing the rewrite
//! can be lost for one tick (systemd appends right after opening, so the window is tiny).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Which processes to account: our descendants (the normal case), or any (tests).
#[derive(Debug, Clone, Copy)]
pub enum Scope {
    Descendants(i32),
    Any,
}

#[derive(Debug, Clone)]
struct Proc {
    ppid: i32,
    live: bool,
}

#[derive(Debug)]
pub struct Cgroups {
    root: PathBuf,
    scope: Scope,
    /// pid -> cgroup directory it was last written into.
    owner: HashMap<i32, PathBuf>,
    /// pids already seen in a directory's `cgroup.procs`, so a re-read does not re-claim them.
    seen: HashMap<PathBuf, HashSet<i32>>,
    /// `INVOCATION_ID` -> directory, learned from owned processes.
    invocations: HashMap<String, PathBuf>,
    /// Last `populated` value written per directory.
    populated: HashMap<PathBuf, bool>,
    /// Directories where an attachment was observed, even if the PID was already gone. A fresh
    /// directory must not get an empty notification before its first attachment.
    seen_attachment: HashSet<PathBuf>,
    /// Directories that looked empty on the previous tick: a process forked just now may not be
    /// attributed yet, so emptiness has to last two ticks.
    looked_empty: HashSet<PathBuf>,
    /// `INVOCATION_ID` of processes that have one, read once (a syscall is slow under proot). A process
    /// without one is read again: during `exec` its environment is not yet the final one.
    env_ids: HashMap<i32, String>,
    /// What the last full pass saw, for [`Cgroups::poll`] to tell a quiet tick by.
    last_pids: Vec<i32>,
    last_dirs: Vec<PathBuf>,
    /// Each of `last_dirs`' modification time, read before the directory was listed.
    dir_stamps: Vec<Option<Stamp>>,
    /// Each `cgroup.procs`' time and size, read before the file was.
    procs_stamps: HashMap<PathBuf, Stamp>,
    last_full: Option<std::time::Instant>,
}

/// A quiet stretch still gets a full pass this often: a process can become a zombie, or change
/// its environment in `exec`, without the set of PIDs changing.
const FULL_PASS_EVERY: Duration = Duration::from_secs(2);

fn read_proc(pid: i32) -> Option<Proc> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // pid (comm) S ppid ...; comm may contain spaces and parentheses
    let rest = &stat[stat.rfind(')')? + 2..];
    let mut f = rest.split_whitespace();
    let state = f.next()?;
    let ppid = f.next()?.parse().ok()?;
    Some(Proc {
        ppid,
        live: !matches!(state, "Z" | "X"),
    })
}

fn invocation_id(pid: i32) -> Option<String> {
    let env = fs::read(format!("/proc/{pid}/environ")).ok()?;
    env.split(|&b| b == 0)
        .find_map(|kv| kv.strip_prefix(b"INVOCATION_ID="))
        .map(|v| String::from_utf8_lossy(v).into_owned())
}

fn cached_invocation_id(cache: &mut HashMap<i32, String>, pid: i32) -> Option<String> {
    if let Some(id) = cache.get(&pid) {
        return Some(id.clone());
    }
    let id = invocation_id(pid)?;
    cache.insert(pid, id.clone());
    Some(id)
}

fn all_pids() -> Vec<i32> {
    fs::read_dir("/proc")
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.file_name().to_str()?.parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// A file's or directory's modification time and size: what one `stat` says of whether it changed.
/// Timestamps are as coarse as the kernel's tick, so a change can hide behind an equal stamp; a full
/// pass reads everything again.
type Stamp = (std::time::SystemTime, u64);

fn stamp(p: &Path) -> Option<Stamp> {
    let m = fs::metadata(p).ok()?;
    Some((m.modified().ok()?, m.len()))
}

fn cgroup_dirs(root: &Path) -> Vec<PathBuf> {
    cgroup_dirs_stamped(root).0
}

/// The cgroup directories under `root`, and each one's [`stamp`] from before it was listed.
fn cgroup_dirs_stamped(root: &Path) -> (Vec<PathBuf>, Vec<Option<Stamp>>) {
    let mut out = vec![];
    let mut stamps = vec![];
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let at = stamp(&d);
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                stack.push(e.path());
            }
        }
        out.push(d);
        stamps.push(at);
    }
    (out, stamps)
}

fn listed_pids(text: &str) -> impl Iterator<Item = i32> + '_ {
    text.split_whitespace().filter_map(|t| t.parse().ok())
}

impl Cgroups {
    pub fn new(root: impl Into<PathBuf>, scope: Scope) -> Cgroups {
        Cgroups {
            root: root.into(),
            scope,
            owner: HashMap::new(),
            seen: HashMap::new(),
            invocations: HashMap::new(),
            populated: HashMap::new(),
            seen_attachment: HashSet::new(),
            looked_empty: HashSet::new(),
            env_ids: HashMap::new(),
            last_pids: Vec::new(),
            last_dirs: Vec::new(),
            dir_stamps: Vec::new(),
            procs_stamps: HashMap::new(),
            last_full: None,
        }
    }

    /// Poll forever (the thread ends with the process).
    pub fn run(mut self, every: Duration) {
        loop {
            self.poll();
            std::thread::sleep(every);
        }
    }

    /// One tick of [`Cgroups::run`]. Reading every process's `stat` is what a tick costs (each
    /// read is a slow syscall under proot, and `/proc` holds every container's processes), so a
    /// tick that finds the same PIDs and cgroups as the last full pass, and no new attachment,
    /// only looks for kill requests. Between full passes it also asks only whether each directory
    /// and `cgroup.procs` changed (one `stat` each) before listing or reading it again. Returns
    /// whether it made a full pass.
    pub fn poll(&mut self) -> bool {
        let recent = self
            .last_full
            .is_some_and(|t| t.elapsed() < FULL_PASS_EVERY);
        let dirs = if recent && self.dirs_unchanged() {
            self.last_dirs.clone()
        } else {
            let (dirs, stamps) = cgroup_dirs_stamped(&self.root);
            self.dir_stamps = stamps;
            // A full pass sets `last_dirs`; until then these stamps must not vouch for another list.
            if dirs != self.last_dirs {
                self.last_dirs.clear();
            }
            dirs
        };
        let attached = self.claim_written_pids(&dirs, recent);
        let mut pids = all_pids();
        pids.sort_unstable();
        let quiet = !attached
            && self.looked_empty.is_empty()
            && recent
            && pids == self.last_pids
            && dirs == self.last_dirs;
        if quiet {
            self.kill_requested(&dirs);
            return false;
        }
        self.full_pass(dirs, pids);
        true
    }

    pub fn tick(&mut self) {
        let started = std::time::Instant::now();
        self.tick_inner();
        if std::env::var_os("DROIDC_CG_DEBUG").is_some() {
            eprintln!(
                "cg: tick {}ms owners={} invocations={} cgroups={}",
                started.elapsed().as_millis(),
                self.owner.len(),
                self.invocations.len(),
                self.populated.len()
            );
        }
    }

    fn tick_inner(&mut self) {
        let dirs = cgroup_dirs(&self.root);
        self.dir_stamps.clear();
        self.claim_written_pids(&dirs, false);
        // Sample /proc after reading the attachments: a live PID written during a
        // poll must not be discarded just because it missed an earlier snapshot.
        let mut pids = all_pids();
        pids.sort_unstable();
        self.full_pass(dirs, pids);
    }

    fn full_pass(&mut self, dirs: Vec<PathBuf>, pids: Vec<i32>) {
        let procs: HashMap<i32, Proc> = pids
            .iter()
            .filter_map(|&p| read_proc(p).map(|i| (p, i)))
            .collect();
        self.owner
            .retain(|p, _| procs.get(p).is_some_and(|i| i.live));
        self.kill_requested(&dirs);
        let members = self.assign(&procs);
        self.write_procs(&dirs, &members);
        self.write_events(&dirs, &members);
        self.last_pids = pids;
        self.last_dirs = dirs;
        self.last_full = Some(std::time::Instant::now());
    }

    fn in_scope(&self, pid: i32, procs: &HashMap<i32, Proc>) -> bool {
        match self.scope {
            Scope::Any => true,
            Scope::Descendants(top) => {
                let mut p = pid;
                for _ in 0..64 {
                    if p == top {
                        return true;
                    }
                    match procs.get(&p) {
                        Some(i) if i.ppid > 1 => p = i.ppid,
                        _ => return false,
                    }
                }
                false
            }
        }
    }

    /// pids newly appended to some `cgroup.procs` move into that directory. Returns whether any did.
    /// Whether every directory of the last listing still has the stamp it had before it was listed.
    fn dirs_unchanged(&self) -> bool {
        !self.last_dirs.is_empty()
            && self.dir_stamps.len() == self.last_dirs.len()
            && self
                .last_dirs
                .iter()
                .zip(&self.dir_stamps)
                .all(|(d, was)| was.is_some() && stamp(d) == *was)
    }

    /// With `trust_stamps`, a `cgroup.procs` whose stamp is the one it had when last read is not
    /// read again.
    fn claim_written_pids(&mut self, dirs: &[PathBuf], trust_stamps: bool) -> bool {
        let mut any = false;
        for d in dirs {
            let file = d.join("cgroup.procs");
            let at = stamp(&file);
            if trust_stamps && at.is_some() && self.procs_stamps.get(d) == at.as_ref() {
                continue;
            }
            let Ok(text) = fs::read_to_string(&file) else {
                self.procs_stamps.remove(d);
                continue;
            };
            match at {
                Some(at) => self.procs_stamps.insert(d.clone(), at),
                None => self.procs_stamps.remove(d),
            };
            let now: HashSet<i32> = listed_pids(&text).collect();
            let seen = self.seen.entry(d.clone()).or_default();
            let mut attached = false;
            for &pid in now.difference(seen) {
                attached = true;
                if std::env::var_os("DROIDC_CG_DEBUG").is_some() {
                    eprintln!("cg: {} lists pid {pid}", d.display());
                }
                self.owner.insert(pid, d.clone());
            }
            *seen = now;
            any |= attached;
            if attached {
                for dir in d.ancestors().take_while(|p| *p != self.root) {
                    // Even an already-dead attachment arms empty notifications. A unit
                    // recreated between polls may also have reset its events file to 1.
                    self.seen_attachment.insert(dir.to_path_buf());
                    if self.populated.get(dir) == Some(&false) {
                        self.populated.remove(dir);
                    }
                }
            }
        }
        self.seen.retain(|d, _| dirs.contains(d));
        self.procs_stamps.retain(|d, _| dirs.contains(d));
        any
    }

    fn kill_requested(&mut self, dirs: &[PathBuf]) {
        for d in dirs {
            let f = d.join("cgroup.kill");
            // Empty, as it is left once handled, or absent: nothing to read.
            if fs::metadata(&f).map_or(true, |m| m.len() == 0) {
                continue;
            }
            if fs::read_to_string(&f)
                .map(|s| s.trim() == "1")
                .unwrap_or(false)
            {
                for (pid, dir) in &self.owner {
                    if dir.starts_with(d) {
                        if let Some(p) = rustix::process::Pid::from_raw(*pid) {
                            let _ = rustix::process::kill_process(p, rustix::process::Signal::KILL);
                        }
                    }
                }
                let _ = fs::write(&f, "");
            }
        }
    }

    /// Live pid -> directory: owned, inherited from an owned ancestor, or matched by `INVOCATION_ID`.
    fn assign(&mut self, procs: &HashMap<i32, Proc>) -> HashMap<i32, PathBuf> {
        // Only a service's processes carry an id of its own. A scope's (or the manager's, in
        // init.scope) environment is whatever its caller had, which names some other unit.
        self.env_ids.retain(|p, _| procs.contains_key(p));
        for (pid, dir) in &self.owner {
            if dir.extension().is_some_and(|e| e == "service") {
                if let Some(id) = cached_invocation_id(&mut self.env_ids, *pid) {
                    self.invocations.insert(id, dir.clone());
                }
            }
        }
        let mut members: HashMap<i32, PathBuf> = HashMap::new();
        let mut pids: Vec<i32> = procs.keys().copied().collect();
        pids.sort_unstable();
        for pid in pids {
            if !procs[&pid].live || !self.in_scope(pid, procs) {
                continue;
            }
            if let Some(dir) = self.owner.get(&pid) {
                members.insert(pid, dir.clone());
                continue;
            }
            // Nearest owned ancestor, except the manager itself (init.scope): everything it starts is
            // appended explicitly, so a process that merely hangs under it was re-parented to it.
            let mut p = procs[&pid].ppid;
            let mut found = None;
            for _ in 0..64 {
                if let Some(d) = self.owner.get(&p) {
                    if d.file_name().is_none_or(|n| n != "init.scope") {
                        found = Some(d.clone());
                    }
                    break;
                }
                match procs.get(&p) {
                    Some(i) if i.ppid > 1 => p = i.ppid,
                    _ => break,
                }
            }
            // an orphan: the environment still names its unit
            let found = found
                .or_else(|| invocation_id(pid).and_then(|id| self.invocations.get(&id).cloned()));
            if let Some(d) = found {
                members.insert(pid, d);
            }
        }
        members
    }

    fn write_procs(&self, dirs: &[PathBuf], members: &HashMap<i32, PathBuf>) {
        for d in dirs {
            let mut mine: Vec<i32> = members
                .iter()
                .filter(|(_, dir)| *dir == d)
                .map(|(p, _)| *p)
                .collect();
            mine.sort_unstable();
            let body: String = mine.iter().map(|p| format!("{p}\n")).collect();
            let path = d.join("cgroup.procs");
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            // Don't erase an append made after claim_written_pids read this file.
            if text == body
                || listed_pids(&text).any(|p| self.seen.get(d).is_none_or(|s| !s.contains(&p)))
            {
                continue;
            }
            let tmp = d.join(".cgroup.procs.new");
            if fs::write(&tmp, &body).is_ok() && fs::rename(&tmp, &path).is_err() {
                let _ = fs::remove_file(&tmp);
            }
        }
    }

    fn write_events(&mut self, dirs: &[PathBuf], members: &HashMap<i32, PathBuf>) {
        let mut empty_now = HashSet::new();
        for d in dirs {
            if d == &self.root {
                continue;
            }
            let mut populated = members.values().any(|m| m.starts_with(d));
            if populated {
                self.seen_attachment.insert(d.clone());
                self.looked_empty.remove(d);
            } else if !self.seen_attachment.contains(d) {
                continue; // nothing has attached yet
            } else if self.populated.get(d) != Some(&false) {
                // newly empty: believe it only once it stayed empty for a whole tick
                if self.looked_empty.contains(d) {
                    empty_now.insert(d.clone());
                } else {
                    self.looked_empty.insert(d.clone());
                    populated = true;
                }
            }
            if self.populated.get(d) == Some(&populated) {
                continue;
            }
            let events = d.join("cgroup.events");
            if !events.exists() {
                continue;
            }
            // Same length either way, written in place: systemd watches the inode.
            let body = format!("populated {}\nfrozen 0\n", populated as u8);
            use std::io::{Seek, Write};
            let wrote = fs::OpenOptions::new()
                .write(true)
                .open(&events)
                .and_then(|mut f| {
                    f.seek(std::io::SeekFrom::Start(0))?;
                    f.write_all(body.as_bytes())
                });
            if wrote.is_ok() {
                self.populated.insert(d.clone(), populated);
            }
        }
        for d in empty_now {
            self.looked_empty.remove(&d);
        }
        self.populated.retain(|d, _| dirs.contains(d));
        self.seen_attachment.retain(|d| dirs.contains(d));
        self.looked_empty.retain(|d| dirs.contains(d));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};

    fn cgroup(root: &Path, name: &str) -> PathBuf {
        let d = root.join(name);
        fs::create_dir_all(&d).unwrap();
        for f in ["cgroup.procs", "cgroup.kill"] {
            fs::write(d.join(f), "").unwrap();
        }
        fs::write(d.join("cgroup.events"), "populated 1\nfrozen 0\n").unwrap();
        d
    }

    fn append(d: &Path, pid: u32) {
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(d.join("cgroup.procs"))
            .unwrap();
        writeln!(f, "{pid}").unwrap();
    }

    fn populated(d: &Path) -> bool {
        fs::read_to_string(d.join("cgroup.events"))
            .unwrap()
            .starts_with("populated 1")
    }

    fn sleeper(inv: Option<&str>) -> Child {
        let mut c = Command::new("sleep");
        c.arg("30");
        // an outer systemd unit's own INVOCATION_ID must not leak in and claim the whole session
        match inv {
            Some(i) => c.env("INVOCATION_ID", i),
            None => c.env_remove("INVOCATION_ID"),
        };
        c.spawn().unwrap()
    }

    fn reap(mut c: Child) {
        let _ = c.kill();
        let _ = c.wait();
    }

    #[test]
    fn a_new_cgroup_is_not_reported_empty_before_its_first_process() {
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let r = tempfile::tempdir().unwrap();
        let a = cgroup(r.path(), "a.slice");
        let mut cg = Cgroups::new(r.path(), Scope::Any);
        for _ in 0..3 {
            cg.tick();
        }
        assert!(populated(&a), "still the initial 'populated 1'");
        let c = sleeper(None);
        append(&a, c.id());
        cg.tick();
        assert!(populated(&a));
        reap(c);
    }

    #[test]
    fn a_process_that_exits_between_polls_still_empties_its_cgroup() {
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let r = tempfile::tempdir().unwrap();
        let slice = cgroup(r.path(), "app.slice");
        let mut cg = Cgroups::new(r.path(), Scope::Any);
        for _ in 0..3 {
            let unit = cgroup(&slice, "quick.service");
            let dirs = cgroup_dirs(r.path());
            cg.claim_written_pids(&dirs, false);
            let mut c = Command::new("true").spawn().unwrap();
            append(&unit, c.id());
            assert!(c.wait().unwrap().success());

            cg.write_procs(&dirs, &HashMap::new());
            assert_eq!(
                fs::read_to_string(unit.join("cgroup.procs")).unwrap(),
                format!("{}\n", c.id()),
                "cleanup must leave the new PID for the next poll"
            );
            cg.tick();
            assert_eq!(fs::read_to_string(unit.join("cgroup.procs")).unwrap(), "");
            cg.tick();
            assert!(!populated(&unit), "exited PID left unit populated");
            assert!(!populated(&slice), "exited PID left slice populated");
            fs::remove_dir_all(&unit).unwrap();
        }
    }

    #[test]
    fn a_poll_makes_a_full_pass_for_an_attachment_and_for_a_pending_emptiness() {
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let r = tempfile::tempdir().unwrap();
        let a = cgroup(r.path(), "a.slice");
        let mut cg = Cgroups::new(r.path(), Scope::Any);
        assert!(cg.poll(), "the first poll has nothing to compare with");
        let mut c = sleeper(None);
        append(&a, c.id());
        assert!(cg.poll(), "a new attachment is not a quiet tick");
        assert!(populated(&a));
        c.kill().unwrap();
        c.wait().unwrap();
        // The exit changes the PIDs; the emptiness it starts must then be followed up at once,
        // whatever else runs on this machine.
        assert!(cg.poll());
        assert!(
            cg.poll(),
            "emptiness waits a tick: that tick must not be skipped"
        );
        assert!(!populated(&a));
    }

    #[test]
    fn a_quiet_poll_still_sees_a_new_cgroup_and_a_kill_request() {
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let r = tempfile::tempdir().unwrap();
        let a = cgroup(r.path(), "a.slice");
        let mut cg = Cgroups::new(r.path(), Scope::Any);
        let mut c = sleeper(None);
        append(&a, c.id());
        assert!(cg.poll());
        // A cgroup made after the listing, with a process in it, is found on the next poll.
        let b = cgroup(&a, "b.service");
        let mut d = sleeper(None);
        append(&b, d.id());
        assert!(cg.poll(), "a new cgroup's attachment is not a quiet tick");
        assert!(populated(&b));
        // A kill request is read on a quiet tick too.
        fs::write(b.join("cgroup.kill"), "1").unwrap();
        cg.poll();
        d.wait().unwrap();
        assert_eq!(fs::read_to_string(b.join("cgroup.kill")).unwrap(), "");
        c.kill().unwrap();
        c.wait().unwrap();
    }

    #[test]
    fn populated_follows_the_processes() {
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let r = tempfile::tempdir().unwrap();
        let a = cgroup(r.path(), "a.slice");
        let mut cg = Cgroups::new(r.path(), Scope::Any);
        let c = sleeper(None);
        append(&a, c.id());
        cg.tick();
        assert!(populated(&a));
        assert_eq!(
            fs::read_to_string(a.join("cgroup.procs")).unwrap(),
            format!("{}\n", c.id())
        );
        reap(c);
        cg.tick();
        assert!(populated(&a), "one empty tick is not believed");
        cg.tick();
        assert!(!populated(&a));
        assert_eq!(fs::read_to_string(a.join("cgroup.procs")).unwrap(), "");
    }

    #[test]
    fn children_inherit_and_nested_cgroups_count_for_their_parents() {
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let r = tempfile::tempdir().unwrap();
        let parent = cgroup(r.path(), "app.slice");
        let child = cgroup(&parent, "app-x.scope");
        let mut cg = Cgroups::new(r.path(), Scope::Any);
        // a shell (owned) whose child `sleep` was never written anywhere
        let sh = Command::new("sh")
            .args(["-c", "sleep 30 & wait"])
            .env_remove("INVOCATION_ID")
            .spawn()
            .unwrap();
        append(&child, sh.id());
        std::thread::sleep(Duration::from_millis(200));
        cg.tick();
        let procs = fs::read_to_string(child.join("cgroup.procs")).unwrap();
        assert_eq!(procs.lines().count(), 2, "shell and its sleep: {procs:?}");
        assert!(populated(&child) && populated(&parent));
        // kill the whole tree through cgroup.kill
        fs::write(parent.join("app-x.scope/cgroup.kill"), "1").unwrap();
        std::thread::sleep(Duration::from_millis(300));
        reap(sh);
        for _ in 0..20 {
            cg.tick();
            if !populated(&child) && !populated(&parent) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!populated(&child) && !populated(&parent));
    }

    #[test]
    fn orphans_are_found_by_invocation_id() {
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let r = tempfile::tempdir().unwrap();
        let unit = cgroup(r.path(), "unit.service");
        let mut cg = Cgroups::new(r.path(), Scope::Any);
        let id = "0123456789abcdef0123456789abcdef";
        let main = sleeper(Some(id));
        append(&unit, main.id());
        cg.tick();
        // a double fork: the middle shell exits at once, the daemon is re-parented away
        let pidfile = r.path().join("daemon.pid");
        let sh = Command::new("sh")
            .args(["-c", &format!("sleep 30 & echo $! > {}", pidfile.display())])
            .env("INVOCATION_ID", id)
            .process_group(0)
            .spawn()
            .unwrap();
        let mut sh = sh;
        sh.wait().unwrap();
        let daemon: i32 = fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        cg.tick();
        let procs = fs::read_to_string(unit.join("cgroup.procs")).unwrap();
        assert!(
            procs.lines().any(|l| l == daemon.to_string()),
            "orphan {daemon} missing from {procs:?}"
        );
        // the main process going away does not end the unit while the daemon lives
        reap(main);
        cg.tick();
        assert!(populated(&unit));
        rustix::process::kill_process(
            rustix::process::Pid::from_raw(daemon).unwrap(),
            rustix::process::Signal::KILL,
        )
        .unwrap();
        // the kernel needs a moment to turn the killed process into a zombie
        for _ in 0..40 {
            cg.tick();
            if !populated(&unit) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!populated(&unit));
    }

    #[test]
    fn orphans_reparented_to_the_manager_are_not_the_managers() {
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let r = tempfile::tempdir().unwrap();
        let init = cgroup(r.path(), "init.scope");
        let unit = cgroup(r.path(), "unit.service");
        let mut cg = Cgroups::new(r.path(), Scope::Any);
        let id = "fedcba9876543210fedcba9876543210";
        // the "manager": owned by init.scope, and it has the same stale id in its environment
        // as the outer world; its child is an orphan of `unit.service`
        let manager = Command::new("sh")
            .args(["-c", "sleep 30 & wait"])
            .env("INVOCATION_ID", "outer")
            .spawn()
            .unwrap();
        append(&init, manager.id());
        let main = sleeper(Some(id));
        append(&unit, main.id());
        let orphan = Command::new("sleep")
            .arg("30")
            .env("INVOCATION_ID", id)
            .spawn()
            .unwrap();
        // pretend the orphan hangs under the manager: only the id says it belongs to the unit
        cg.tick();
        let u = fs::read_to_string(unit.join("cgroup.procs")).unwrap();
        assert!(u.lines().any(|l| l == orphan.id().to_string()), "{u:?}");
        let i = fs::read_to_string(init.join("cgroup.procs")).unwrap();
        assert!(!i.lines().any(|l| l == orphan.id().to_string()), "{i:?}");
        reap(orphan);
        reap(main);
        reap(manager);
    }

    #[test]
    fn a_pid_written_elsewhere_moves() {
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let r = tempfile::tempdir().unwrap();
        let a = cgroup(r.path(), "a");
        let b = cgroup(r.path(), "b");
        let mut cg = Cgroups::new(r.path(), Scope::Any);
        let c = sleeper(None);
        append(&a, c.id());
        cg.tick();
        append(&b, c.id());
        cg.tick();
        cg.tick();
        assert!(!populated(&a) && populated(&b));
        reap(c);
    }
}
