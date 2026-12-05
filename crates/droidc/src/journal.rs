//! Stand-ins for journald's sockets, so the guest has somewhere to log to.
//!
//! Without systemd as PID 1 nothing listens on `/run/systemd/journal/`. `dbus-broker-launch` exits at
//! startup when the datagram socket is missing, and `systemd --user` logs "Failed to connect stdout to
//! the journal socket" for every unit and drops that output. This binds:
//!
//! * `/run/systemd/journal/socket`: native-protocol datagrams (`sd_journal_send`, the manager's own log);
//! * `/run/systemd/journal/stdout`: the stream socket units' stdout/stderr go to (`StandardOutput=journal`).
//!
//! Prefer the image's journald. The fallback persists bounded records in the user's runtime
//! directory; stderr and Android forwarding remain opt-in.

use crate::logcat::{Level, Logcat};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::fs;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const JOURNAL_SOCKET: &str = "/run/systemd/journal/socket";
pub const STDOUT_SOCKET: &str = "/run/systemd/journal/stdout";
pub const SYSLOG_SOCKET: &str = "/run/systemd/journal/dev-log";
pub const MAX_LOG_BYTES: usize = 1024 * 1024;
const MAX_LINE_BYTES: usize = 64 * 1024;

/// Where received records go.
#[derive(Debug, Default)]
pub struct Config {
    pub print: bool,
    pub logcat: Option<Logcat>,
    pub store: Option<Mutex<Store>>,
}

impl Config {
    pub fn from_env() -> Config {
        Config {
            print: print_enabled(),
            logcat: Logcat::from_env(),
            store: None,
        }
    }

    fn emit(&self, r: &Record) {
        if let Some(store) = &self.store {
            if let Err(e) = store
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .append(r)
            {
                eprintln!("warn: could not persist journal record: {e}");
                if !self.print {
                    eprintln!("journal: {}", r.display());
                }
            }
        }
        if self.print {
            eprintln!("journal: {}", r.display());
        }
        if let Some(l) = &self.logcat {
            l.log(Level::from_syslog(r.priority), r.tag(), &r.message);
        }
    }
}

/// `DROIDC_JOURNAL=stderr`.
pub fn print_enabled() -> bool {
    std::env::var("DROIDC_JOURNAL").as_deref() == Ok("stderr")
}

/// Bind the datagram socket and, with `stream`, the stdout stream socket. Each is served by detached
/// threads for the life of the process. Best effort: a socket someone else already listens on is
/// left alone, and an unwritable `/run` just means there are no stand-ins.
pub fn start(stream: bool) {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    if let Some(runtime) = runtime {
        start_fallback(&runtime, stream);
    } else {
        eprintln!("warn: journal fallback needs XDG_RUNTIME_DIR; logging to stderr");
        start_sockets(
            stream,
            Arc::new(Config {
                print: true,
                ..Config::from_env()
            }),
        );
    }
}

fn start_sockets(stream: bool, cfg: Arc<Config>) {
    start_datagram_at(Path::new(JOURNAL_SOCKET), cfg.clone());
    start_syslog_at(Path::new(SYSLOG_SOCKET), cfg.clone());
    if stream {
        start_stream_at(Path::new(STDOUT_SOCKET), cfg);
    }
}

/// Called before starting either bus. Keep the returned child and reap it at shutdown; if it dies,
/// call [`start_fallback`] before restarting any services that connect their stdout to the journal.
pub fn start_services(runtime: &Path, stream: bool) -> Option<Child> {
    if native_listening() {
        return None;
    }
    let executable = [
        "/usr/lib/systemd/systemd-journald",
        "/lib/systemd/systemd-journald",
    ]
    .into_iter()
    .map(Path::new)
    .find(|p| fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0));
    let native = executable.and_then(|executable| {
        match start_native(executable, runtime, Path::new("/run")) {
            Ok(child) => Some(child),
            Err(e) => {
                eprintln!("warn: image systemd-journald could not start: {e}");
                None
            }
        }
    });
    if native.is_none() {
        eprintln!(
            "warn: using bounded journal fallback; read it with droidc log --read (not journalctl)"
        );
        start_fallback(runtime, stream);
    }
    native
}

pub fn native_listening() -> bool {
    UnixStream::connect(STDOUT_SOCKET).is_ok()
        && UnixDatagram::unbound()
            .and_then(|s| s.connect(JOURNAL_SOCKET))
            .is_ok()
}

/// The native server opens its own sockets, without competing fallback listeners.
pub fn start_native(executable: &Path, runtime: &Path, run: &Path) -> io::Result<Child> {
    let journal = run.join("systemd/journal");
    fs::create_dir_all(run.join("log/journal"))?;
    fs::create_dir_all(&journal)?;
    configure_native(run)?;
    for name in ["socket", "stdout", "dev-log"] {
        let path = journal.join(name);
        if !prepare(&path, |p| {
            if name == "stdout" {
                UnixStream::connect(p).is_ok()
            } else {
                UnixDatagram::unbound().and_then(|s| s.connect(p)).is_ok()
            }
        }) {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("journal socket {} already in use or unsafe", path.display()),
            ));
        }
    }
    let uid = rustix::process::getuid().as_raw();
    let mut command = Command::new(executable);
    let shim = std::env::var_os("DROIDC_CGSHIM")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/lib/droidc/cgshim.so"));
    if shim.is_file() {
        let inherited = std::env::var("LD_PRELOAD").unwrap_or_default();
        command.env("LD_PRELOAD", format!("{} {inherited}", shim.display()));
    }
    let mut child = command
        .env("XDG_RUNTIME_DIR", runtime)
        .env("CGSHIM_JOURNAL_UID", uid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()?;
    for _ in 0..100 {
        match child.try_wait() {
            Ok(Some(status)) => {
                return Err(io::Error::other(format!("journald exited with {status}")))
            }
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        }
        if UnixStream::connect(journal.join("stdout")).is_ok()
            && UnixDatagram::unbound()
                .and_then(|s| s.connect(journal.join("socket")))
                .is_ok()
        {
            watch_user_aliases(child.id(), run.join("log/journal"), uid);
            return Ok(child);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "journald did not open its sockets",
    ))
}

/// Volatile journald keeps all records in system journals, while journalctl --user opens only
/// user-UID journals. In this single-user guest, aliases expose those same files without copying.
fn user_aliases(root: &Path, uid: u32) -> io::Result<()> {
    for machine in fs::read_dir(root)?.flatten() {
        if !machine.file_type()?.is_dir() {
            continue;
        }
        for entry in fs::read_dir(machine.path())?.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !entry.file_type()?.is_file() {
                continue;
            }
            let suffix = if name == "system.journal" {
                Some(".journal")
            } else {
                name.strip_prefix("system")
                    .filter(|s| s.starts_with('@') && s.ends_with(".journal"))
            };
            if let Some(suffix) = suffix {
                let alias = machine.path().join(format!("user-{uid}{suffix}"));
                match std::os::unix::fs::symlink(name, alias) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                }
            }
        }
        // Vacuum can remove archived files. Do not leave an unbounded collection of dead aliases.
        for entry in fs::read_dir(machine.path())?.flatten() {
            if entry.file_type()?.is_symlink()
                && entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(&format!("user-{uid}@"))
                && fs::read_link(entry.path()).is_ok_and(|target| {
                    target.components().count() == 1
                        && target.to_string_lossy().starts_with("system@")
                })
                && !entry.path().exists()
            {
                fs::remove_file(entry.path())?;
            }
        }
    }
    Ok(())
}

fn watch_user_aliases(pid: u32, root: PathBuf, uid: u32) {
    if let Err(e) = user_aliases(&root, uid) {
        eprintln!("warn: could not expose volatile user journal: {e}");
    }
    // The process start time prevents a recycled pid keeping this watcher alive after shutdown.
    let process = format!("/proc/{pid}/stat");
    let started = fs::read_to_string(&process).ok().and_then(|s| {
        s.rsplit_once(')').map(|(_, rest)| {
            rest.split_whitespace()
                .nth(19)
                .unwrap_or_default()
                .to_string()
        })
    });
    std::thread::spawn(move || {
        while started.is_some()
            && fs::read_to_string(&process).ok().and_then(|s| {
                s.rsplit_once(')').map(|(_, rest)| {
                    rest.split_whitespace()
                        .nth(19)
                        .unwrap_or_default()
                        .to_string()
                })
            }) == started
        {
            std::thread::sleep(Duration::from_millis(500));
            if let Err(e) = user_aliases(&root, uid) {
                eprintln!("warn: volatile user journal aliases: {e}");
                break;
            }
        }
    });
}

/// Defaults in /run only, never editing the image's administrator configuration. Explicit image
/// settings win; volatile storage prevents an unprivileged guest from trying to flush to /var.
fn configure_native(run: &Path) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    const MARKER: &str = "# Written by droidc: runtime journal defaults\n";
    let mut settings = format!("{MARKER}[Journal]\n");
    let mut sources = vec![PathBuf::from("/etc/systemd/journald.conf")];
    for base in [
        PathBuf::from("/usr/lib/systemd/journald.conf.d"),
        PathBuf::from("/usr/local/lib/systemd/journald.conf.d"),
        PathBuf::from("/etc/systemd/journald.conf.d"),
        run.join("systemd/journald.conf.d"),
    ] {
        if let Ok(entries) = fs::read_dir(&base) {
            sources.extend(entries.flatten().map(|e| e.path()).filter(|p| {
                p.extension().is_some_and(|e| e == "conf")
                    && p.file_name()
                        .is_none_or(|name| name != "00-droidc-runtime.conf")
            }));
        }
    }
    let configured: Vec<String> = sources
        .iter()
        .filter_map(|p| fs::read_to_string(p).ok())
        .collect();
    for (key, value) in [
        ("Storage", "volatile"),
        ("RuntimeMaxUse", "16M"),
        ("RuntimeMaxFileSize", "4M"),
        ("RuntimeMaxFiles", "4"),
    ] {
        if !configured.iter().any(|s| {
            s.lines().any(|line| {
                line.split_once('=')
                    .is_some_and(|(name, _)| name.trim() == key)
            })
        }) {
            writeln!(&mut settings, "{key}={value}").expect("writing a String");
        }
    }
    let dir = run.join("systemd/journald.conf.d");
    fs::create_dir_all(&dir)?;
    let path = dir.join("00-droidc-runtime.conf");
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
    {
        Ok(mut file) => file.write_all(settings.as_bytes()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let mut file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)?;
            let metadata = file.metadata()?;
            if !metadata.is_file()
                || metadata.nlink() != 1
                || metadata.uid() != rustix::process::getuid().as_raw()
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unsafe runtime journald defaults",
                ));
            }
            let mut previous = String::new();
            (&mut file).take(4096).read_to_string(&mut previous)?;
            if previous.starts_with(MARKER) {
                file.seek(SeekFrom::Start(0))?;
                file.write_all(settings.as_bytes())?;
                file.set_len(settings.len() as u64)?;
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Optional native forwarding; the keeper owns and reaps this child alongside journald.
pub fn start_forwarding() -> Option<Child> {
    let cfg = Config::from_env();
    if !cfg.print && cfg.logcat.is_none() {
        return None;
    }
    let mut child = match Command::new("journalctl")
        .args(["--follow", "--lines=0", "--output=json", "--no-pager"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            eprintln!("warn: native journal forwarding unavailable: {e}");
            return None;
        }
    };
    let stdout = child.stdout.take().expect("piped journalctl stdout");
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut bytes = Vec::new();
        loop {
            bytes.clear();
            if reader
                .by_ref()
                .take(MAX_LOG_BYTES as u64)
                .read_until(b'\n', &mut bytes)
                .unwrap_or(0)
                == 0
            {
                break;
            }
            if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                if let Some(record) = Record::from_journal_json(&value) {
                    cfg.emit(&record);
                }
            }
        }
    });
    Some(child)
}
/// Persist records even when journald is unavailable or exits unexpectedly.
pub fn start_fallback(runtime: &Path, stream: bool) {
    let mut cfg = Config::from_env();
    match Store::open(runtime) {
        Ok(store) => cfg.store = Some(Mutex::new(store)),
        Err(e) => {
            eprintln!("warn: could not open fallback journal: {e}; logging to stderr");
            cfg.print = true;
        }
    }
    start_sockets(stream, Arc::new(cfg));
}

#[derive(Debug, Serialize, Deserialize)]
struct StoredRecord {
    sequence: u64,
    #[serde(flatten)]
    record: Record,
}

/// A private, bounded NDJSON file. Compaction keeps the newest complete records in the same inode.
#[derive(Debug)]
pub struct Store {
    file: File,
    sequence: u64,
}

fn log_file(runtime: &Path, write: bool) -> io::Result<File> {
    use rustix::fs::{open, openat, Mode, OFlags};
    let dir = runtime.join("droidc");
    if write {
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    let directory: File = open(
        &dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW,
        Mode::empty(),
    )?
    .into();
    let metadata = directory.metadata()?;
    if metadata.uid() != rustix::process::getuid().as_raw() || metadata.mode() & 0o022 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe journal directory",
        ));
    }
    let flags = if write {
        OFlags::RDWR | OFlags::CREATE
    } else {
        OFlags::RDONLY
    };
    let file: File = openat(
        &directory,
        "journal.log",
        flags | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::from_bits_truncate(0o600),
    )?
    .into();
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.uid() != rustix::process::getuid().as_raw()
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe journal file",
        ));
    }
    if write {
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

impl Store {
    pub fn open(runtime: &Path) -> io::Result<Self> {
        let mut file = log_file(runtime, true)?;
        if file.metadata()?.len() > MAX_LOG_BYTES as u64 {
            file.set_len(0)?;
        }
        let mut bytes = Vec::new();
        (&mut file)
            .take(MAX_LOG_BYTES as u64)
            .read_to_end(&mut bytes)?;
        if bytes.last().is_some_and(|last| *last != b'\n') {
            let complete = bytes
                .iter()
                .rposition(|byte| *byte == b'\n')
                .map_or(0, |pos| pos + 1);
            file.set_len(complete as u64)?;
        }
        let sequence = read_records(&mut file)?.last().map_or(0, |r| r.sequence);
        Ok(Self { file, sequence })
    }

    pub fn append(&mut self, record: &Record) -> io::Result<()> {
        self.sequence = self.sequence.saturating_add(1).max(
            u64::try_from(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_micros(),
            )
            .unwrap_or(u64::MAX),
        );
        let mut bounded = record.clone();
        for value in [&mut bounded.message, &mut bounded.ident, &mut bounded.unit] {
            if value.len() > MAX_LINE_BYTES {
                let mut end = MAX_LINE_BYTES;
                while !value.is_char_boundary(end) {
                    end -= 1;
                }
                value.truncate(end);
            }
        }
        let mut line = serde_json::to_vec(&StoredRecord {
            sequence: self.sequence,
            record: bounded,
        })?;
        while line.len() + 1 > MAX_LOG_BYTES / 2 {
            let mut entry: StoredRecord = serde_json::from_slice(&line)?;
            let longest = [
                &mut entry.record.message,
                &mut entry.record.ident,
                &mut entry.record.unit,
            ]
            .into_iter()
            .max_by_key(|s| s.len())
            .expect("three fields");
            let mut end = longest.len() / 2;
            while !longest.is_char_boundary(end) {
                end -= 1;
            }
            longest.truncate(end);
            line = serde_json::to_vec(&entry)?;
        }
        line.push(b'\n');
        let size = self.file.seek(SeekFrom::End(0))?;
        if size + line.len() as u64 > MAX_LOG_BYTES as u64 {
            self.file.seek(SeekFrom::Start(0))?;
            let mut bytes = Vec::new();
            (&mut self.file)
                .take(MAX_LOG_BYTES as u64)
                .read_to_end(&mut bytes)?;
            let start = bytes.len().saturating_sub(MAX_LOG_BYTES / 2);
            let start = bytes[start..]
                .iter()
                .position(|b| *b == b'\n')
                .map_or(bytes.len(), |n| start + n + 1);
            self.file.seek(SeekFrom::Start(0))?;
            self.file.write_all(&bytes[start..])?;
            self.file.set_len((bytes.len() - start) as u64)?;
        }
        self.file.write_all(&line)
    }
}

fn read_records(file: &mut File) -> io::Result<Vec<StoredRecord>> {
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    file.take(MAX_LOG_BYTES as u64).read_to_end(&mut bytes)?;
    Ok(bytes
        .split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect())
}

/// Read the fallback, optionally following new records across compaction. No Android logd needed.
pub fn read(
    runtime: &Path,
    unit: Option<&str>,
    follow: bool,
    out: &mut impl Write,
) -> io::Result<()> {
    let mut file = log_file(runtime, false)?;
    let mut sequence = 0;
    loop {
        for entry in read_records(&mut file)? {
            if entry.sequence > sequence {
                if unit.is_none_or(|unit| entry.record.unit == unit) {
                    writeln!(out, "{}", entry.record.display())?;
                }
                sequence = entry.sequence;
            }
        }
        out.flush()?;
        if !follow {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// A socket file left by a previous session refuses connections; only a live listener is kept.
fn prepare(path: &Path, live: impl Fn(&Path) -> bool) -> bool {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.file_type().is_socket() || live(path) || fs::remove_file(path).is_err() {
                return false;
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return false,
    }
    path.parent().is_none_or(|p| fs::create_dir_all(p).is_ok())
}

pub fn start_syslog_at(path: &Path, cfg: Arc<Config>) {
    let live = |p: &Path| UnixDatagram::unbound().and_then(|c| c.connect(p)).is_ok();
    if !prepare(path, live) {
        return;
    }
    let Ok(sock) = UnixDatagram::bind(path) else {
        return;
    };
    std::thread::spawn(move || {
        let mut buf = vec![0; MAX_LINE_BYTES];
        while let Ok(n) = sock.recv(&mut buf) {
            if let Some(record) = Record::syslog(&buf[..n]) {
                cfg.emit(&record);
            }
        }
    });
}

pub fn start_datagram_at(path: &Path, cfg: Arc<Config>) {
    let live = |p: &Path| UnixDatagram::unbound().and_then(|c| c.connect(p)).is_ok();
    if !prepare(path, live) {
        return;
    }
    let Ok(sock) = UnixDatagram::bind(path) else {
        return;
    };
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 65536];
        while let Ok(n) = sock.recv(&mut buf) {
            if let Some(r) = Record::parse(&buf[..n]) {
                cfg.emit(&r);
            }
        }
    });
}

pub fn start_stream_at(path: &Path, cfg: Arc<Config>) {
    if !prepare(path, |p| UnixStream::connect(p).is_ok()) {
        return;
    }
    let Ok(listener) = UnixListener::bind(path) else {
        return;
    };
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let cfg = cfg.clone();
            std::thread::spawn(move || serve_stream(conn, &cfg));
        }
    });
}

/// journald's stdout stream protocol: seven header lines (identifier, unit, default priority,
/// level prefix, three forwarding flags), then log lines until EOF. With the level prefix on, a line
/// may start with `<N>` to set its own priority.
fn serve_stream(conn: UnixStream, cfg: &Config) {
    let mut r = BufReader::new(conn);
    let mut header = Vec::with_capacity(7);
    for _ in 0..7 {
        let mut l = String::new();
        if r.by_ref()
            .take(MAX_LINE_BYTES as u64)
            .read_line(&mut l)
            .unwrap_or(0)
            == 0
            || !l.ends_with('\n')
        {
            return;
        }
        header.push(l.trim_end().to_string());
    }
    let ident = if header[0].is_empty() {
        header[1].clone()
    } else {
        header[0].clone()
    };
    // Units pass facility|level (a daemon's info is 3<<3|6 = 30); only the level matters here.
    let default_priority = header[2].parse::<u8>().map_or(6, |p| p & 7);
    let prefixed = header[3] == "1";
    let mut raw = Vec::new();
    loop {
        raw.clear();
        match r
            .by_ref()
            .take(MAX_LINE_BYTES as u64)
            .read_until(b'\n', &mut raw)
        {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let line = String::from_utf8_lossy(&raw);
        let line = line.trim_end_matches(['\n', '\r']);
        let (priority, message) = match line.as_bytes() {
            [b'<', d @ b'0'..=b'7', b'>', ..] if prefixed => (d - b'0', &line[3..]),
            _ => (default_priority, line),
        };
        if !message.is_empty() {
            cfg.emit(&Record {
                ident: ident.clone(),
                unit: header[1].clone(),
                priority,
                message: message.to_string(),
            });
        }
    }
}

/// One journal entry, reduced to what a log line needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub ident: String,
    #[serde(default)]
    pub unit: String,
    pub priority: u8,
    pub message: String,
}

impl Record {
    fn from_journal_json(value: &serde_json::Value) -> Option<Self> {
        let message = if let Some(message) = value["MESSAGE"].as_str() {
            message.to_string()
        } else {
            let bytes: Option<Vec<u8>> = value["MESSAGE"]
                .as_array()?
                .iter()
                .map(|byte| u8::try_from(byte.as_u64()?).ok())
                .collect();
            String::from_utf8_lossy(&bytes?).into_owned()
        };
        Some(Self {
            ident: value["SYSLOG_IDENTIFIER"]
                .as_str()
                .or_else(|| value["_COMM"].as_str())
                .unwrap_or_default()
                .into(),
            unit: value["_SYSTEMD_USER_UNIT"]
                .as_str()
                .unwrap_or_default()
                .into(),
            priority: value["PRIORITY"]
                .as_str()
                .and_then(|s| s.parse().ok())
                .unwrap_or(6),
            message,
        })
    }
    pub fn tag(&self) -> &str {
        if self.ident.is_empty() {
            "journal"
        } else {
            &self.ident
        }
    }

    pub fn display(&self) -> String {
        let ident = self.ident.replace(['\n', '\r', '\u{1b}'], " ");
        let unit = self.unit.replace(['\n', '\r', '\u{1b}'], " ");
        let message = self.message.replace(['\n', '\r', '\u{1b}'], " ");
        if self.unit.is_empty() {
            format!("{ident}: {message}")
        } else {
            format!("{ident} [{unit}]: {message}")
        }
    }

    /// Traditional syslog datagrams: priority, optional RFC3164 timestamp, identifier and message.
    pub fn syslog(data: &[u8]) -> Option<Self> {
        let data = std::str::from_utf8(data)
            .ok()?
            .trim_end_matches(['\0', '\n']);
        let end = data.find('>')?;
        let priority = data
            .strip_prefix('<')?
            .get(..end.checked_sub(1)?)?
            .parse::<u8>()
            .ok()?
            & 7;
        let mut body = data.get(end + 1..)?.trim_start();
        if body.len() >= 16
            && body.as_bytes().get(3) == Some(&b' ')
            && body.as_bytes().get(6) == Some(&b' ')
            && body.as_bytes().get(9) == Some(&b':')
        {
            body = body.get(16..)?;
        }
        let (ident, message) = body.split_once(": ").unwrap_or(("", body));
        Some(Self {
            ident: ident.split('[').next().unwrap_or(ident).into(),
            unit: String::new(),
            priority,
            message: message.into(),
        })
    }

    /// A native-protocol datagram: `KEY=value\n` fields, with binary fields framed as
    /// `KEY\n<u64 LE length><data>\n`. `None` without a `MESSAGE`.
    pub fn parse(mut d: &[u8]) -> Option<Record> {
        let (mut ident, mut msg, mut priority, mut unit) = (None, None, 6u8, String::new());
        while !d.is_empty() {
            let nl = d.iter().position(|&b| b == b'\n')?;
            let line = &d[..nl];
            let (key, val, used) = if let Some(eq) = line.iter().position(|&b| b == b'=') {
                (&line[..eq], &line[eq + 1..], nl + 1)
            } else {
                let len = u64::from_le_bytes(d.get(nl + 1..nl + 9)?.try_into().ok()?);
                // A sender picks this length; one past the datagram's end is malformed, not a crash.
                let end = usize::try_from(len).ok()?.checked_add(nl + 9)?;
                if d.get(end) != Some(&b'\n') {
                    return None;
                }
                (line, d.get(nl + 9..end)?, end.checked_add(1)?)
            };
            match key {
                b"MESSAGE" => msg = Some(String::from_utf8_lossy(val).into_owned()),
                b"PRIORITY" => {
                    priority = String::from_utf8_lossy(val)
                        .trim()
                        .parse()
                        .unwrap_or(priority)
                }
                b"SYSLOG_IDENTIFIER" | b"_COMM" if ident.is_none() => {
                    ident = Some(String::from_utf8_lossy(val).into_owned())
                }
                b"_SYSTEMD_USER_UNIT" | b"SYSTEMD_USER_UNIT" | b"USER_UNIT" => {
                    unit = String::from_utf8_lossy(val).into_owned()
                }
                _ => {}
            }
            d = d.get(used..)?;
        }
        Some(Record {
            ident: ident.unwrap_or_default(),
            unit,
            priority,
            message: msg?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::Duration;

    fn directory() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix(".journal-test-")
            .tempdir()
            .unwrap()
    }

    #[test]
    fn fallback_persists_unit_separately_and_filters_and_bounds_records() {
        let d = directory();
        let mut store = Store::open(d.path()).unwrap();
        let mut record = Record {
            ident: "shared-tag".into(),
            unit: "first.service".into(),
            priority: 6,
            message: "first".into(),
        };
        store.append(&record).unwrap();
        record.unit = "second.service".into();
        record.message = "second".into();
        store.append(&record).unwrap();
        let mut out = Vec::new();
        read(d.path(), Some("second.service"), false, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "shared-tag [second.service]: second\n"
        );
        assert_eq!(
            fs::metadata(d.path().join("droidc/journal.log"))
                .unwrap()
                .mode()
                & 0o777,
            0o600
        );
        record.message = "x".repeat(MAX_LINE_BYTES * 2);
        for _ in 0..80 {
            store.append(&record).unwrap();
        }

        assert!(store.file.metadata().unwrap().len() <= MAX_LOG_BYTES as u64);
        let entries = read_records(&mut store.file).unwrap();
        assert!(!entries.is_empty());
        assert!(entries
            .iter()
            .all(|r| r.record.message.len() <= MAX_LINE_BYTES));
        assert!(entries.windows(2).all(|r| r[0].sequence < r[1].sequence));
        record.ident = "\u{1}".repeat(MAX_LINE_BYTES);
        record.unit = "\u{2}".repeat(MAX_LINE_BYTES);
        record.message = "\u{3}".repeat(MAX_LINE_BYTES);
        store.append(&record).unwrap();
        assert!(store.file.metadata().unwrap().len() <= MAX_LOG_BYTES as u64);
        assert!(!read_records(&mut store.file).unwrap().is_empty());
    }

    #[test]
    fn native_forwarding_decodes_binary_messages_and_keeps_unit() {
        let record = Record::from_journal_json(&serde_json::json!({
            "MESSAGE": [104, 105, 255],
            "SYSLOG_IDENTIFIER": "native",
            "_SYSTEMD_USER_UNIT": "native.service",
            "PRIORITY": "3",
        }))
        .unwrap();
        assert_eq!(record.message, "hi\u{fffd}");
        assert_eq!(record.unit, "native.service");
        assert_eq!(record.priority, 3);
        assert!(Record::from_journal_json(&serde_json::json!({"MESSAGE":[999]})).is_none());
    }

    #[test]
    fn fallback_rejects_symlinks_hardlinks_and_nonregular_files() {
        let d = directory();
        let target = d.path().join("untouched");
        fs::write(&target, "keep").unwrap();
        fs::create_dir(d.path().join("droidc")).unwrap();
        let log = d.path().join("droidc/journal.log");
        std::os::unix::fs::symlink(&target, &log).unwrap();
        assert!(Store::open(d.path()).is_err());
        fs::remove_file(&log).unwrap();
        fs::hard_link(&target, &log).unwrap();
        assert!(Store::open(d.path()).is_err());
        fs::remove_file(&log).unwrap();
        fs::create_dir(&log).unwrap();
        assert!(Store::open(d.path()).is_err());
        assert_eq!(fs::read_to_string(target).unwrap(), "keep");
        fs::remove_dir_all(d.path().join("droidc")).unwrap();
        std::os::unix::fs::symlink(d.path(), d.path().join("droidc")).unwrap();
        assert!(Store::open(d.path()).is_err());
    }

    #[test]
    fn reopening_repairs_an_interrupted_final_record_before_appending() {
        let d = directory();
        let record = Record {
            ident: "tag".into(),
            unit: "test.service".into(),
            priority: 6,
            message: "before".into(),
        };
        let mut store = Store::open(d.path()).unwrap();
        store.append(&record).unwrap();
        store
            .file
            .write_all(b"{\"sequence\":123,\"message\":\"interrupted")
            .unwrap();
        drop(store);
        let mut store = Store::open(d.path()).unwrap();
        let mut after = record;
        after.message = "after".into();
        store.append(&after).unwrap();
        let entries = read_records(&mut store.file).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].record.message, "before");
        assert_eq!(entries[1].record.message, "after");
        assert!(entries[0].sequence < entries[1].sequence);
    }

    #[test]
    fn manager_failure_datagrams_are_readable_by_user_unit() {
        let d = directory();
        let record = Record::parse(
            b"SYSLOG_IDENTIFIER=systemd\nUSER_UNIT=failed.service\nMESSAGE=Failed to spawn service\n",
        ).unwrap();
        assert_eq!(record.unit, "failed.service");
        Store::open(d.path()).unwrap().append(&record).unwrap();
        let mut output = Vec::new();
        read(d.path(), Some("failed.service"), false, &mut output).unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "systemd [failed.service]: Failed to spawn service\n"
        );
    }

    #[test]
    fn socket_preparation_never_clobbers_regular_files_or_symlinks() {
        let d = directory();
        let p = d.path().join("socket");
        fs::write(&p, "keep").unwrap();
        assert!(!prepare(&p, |_| false));
        assert_eq!(fs::read_to_string(&p).unwrap(), "keep");
        fs::remove_file(&p).unwrap();
        std::os::unix::fs::symlink(d.path().join("absent"), &p).unwrap();
        assert!(!prepare(&p, |_| false));
        assert!(fs::symlink_metadata(p).unwrap().file_type().is_symlink());
    }

    #[test]
    fn syslog_socket_persists_messages_and_stream_keeps_unit() {
        let d = directory();
        let cfg = Arc::new(Config {
            store: Some(Mutex::new(Store::open(d.path()).unwrap())),
            ..Config::default()
        });
        let syslog = d.path().join("dev-log");
        start_syslog_at(&syslog, cfg.clone());
        let sender = UnixDatagram::unbound().unwrap();
        sender
            .send_to(b"<30>Dec  5 05:00:00 logger[42]: syslog message\0", &syslog)
            .unwrap();
        let stdout = d.path().join("stdout");
        start_stream_at(&stdout, cfg);
        let mut sender = UnixStream::connect(stdout).unwrap();
        sender
            .write_all(b"identifier\nexample.service\n6\n0\n0\n0\n0\nunit message\n")
            .unwrap();
        drop(sender);
        for _ in 0..100 {
            let text = fs::read_to_string(d.path().join("droidc/journal.log")).unwrap();
            if text.contains("syslog message") && text.contains("unit message") {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut out = Vec::new();
        read(d.path(), Some("example.service"), false, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "identifier [example.service]: unit message\n"
        );
        let syslog = Record::syslog(b"<30>Dec  5 05:00:00 logger[42]: syslog message\0").unwrap();
        assert_eq!(syslog.ident, "logger");
        assert_eq!(syslog.priority, 6);
        assert_eq!(syslog.message, "syslog message");
        for invalid in [b">".as_slice(), b"<>bad", b"no header", b"<999>bad"] {
            assert!(Record::syslog(invalid).is_none());
        }
    }

    #[test]
    fn missing_native_executable_fails_before_binding_sockets() {
        let d = directory();
        assert!(start_native(&d.path().join("missing"), d.path(), &d.path().join("run")).is_err());
        assert!(!d.path().join("run/systemd/journal/socket").exists());
    }

    #[test]
    fn volatile_aliases_follow_rotation_and_remove_only_generated_dead_links() {
        let d = directory();
        let machine = d.path().join("machine-id");
        fs::create_dir(&machine).unwrap();
        fs::write(machine.join("system.journal"), "current").unwrap();
        fs::write(machine.join("system@old.journal"), "old").unwrap();
        std::os::unix::fs::symlink("admin-missing", machine.join("user-1001@admin.journal"))
            .unwrap();
        user_aliases(d.path(), 1001).unwrap();
        assert_eq!(
            fs::read_to_string(machine.join("user-1001.journal")).unwrap(),
            "current"
        );
        assert_eq!(
            fs::read_to_string(machine.join("user-1001@old.journal")).unwrap(),
            "old"
        );
        fs::remove_file(machine.join("system@old.journal")).unwrap();
        fs::write(machine.join("system@new.journal"), "new").unwrap();
        user_aliases(d.path(), 1001).unwrap();
        assert!(fs::symlink_metadata(machine.join("user-1001@old.journal")).is_err());
        assert_eq!(
            fs::read_to_string(machine.join("user-1001@new.journal")).unwrap(),
            "new"
        );
        assert!(fs::symlink_metadata(machine.join("user-1001@admin.journal")).is_ok());
    }

    #[test]
    fn native_runtime_defaults_refresh_but_preserve_admin_files_and_symlinks() {
        let d = directory();
        configure_native(d.path()).unwrap();
        let defaults = d
            .path()
            .join("systemd/journald.conf.d/00-droidc-runtime.conf");
        assert!(fs::read_to_string(&defaults)
            .unwrap()
            .contains("RuntimeMaxUse=16M"));
        fs::write(
            d.path().join("systemd/journald.conf.d/90-admin.conf"),
            "[Journal]\nRuntimeMaxUse=8M\n",
        )
        .unwrap();
        configure_native(d.path()).unwrap();
        assert!(!fs::read_to_string(&defaults)
            .unwrap()
            .contains("RuntimeMaxUse="));
        fs::write(&defaults, "[Journal]\nStorage=persistent\n").unwrap();
        configure_native(d.path()).unwrap();
        assert_eq!(
            fs::read_to_string(&defaults).unwrap(),
            "[Journal]\nStorage=persistent\n"
        );
        fs::remove_file(&defaults).unwrap();
        std::os::unix::fs::symlink(d.path().join("untouched"), &defaults).unwrap();
        assert!(configure_native(d.path()).is_err());
        assert!(!d.path().join("untouched").exists());
    }

    #[test]
    fn native_journalctl_user_reads_real_stdout_in_isolated_proot() {
        let proot = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|p| p.join("proot"))
            .find(|p| p.is_file());
        let native = Path::new("/usr/lib/systemd/systemd-journald");
        if proot.is_none() || !native.is_file() || !Path::new("/usr/bin/journalctl").is_file() {
            eprintln!("native journal integration requires proot, systemd-journald and journalctl");
            return;
        }
        let _children = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
                .args(["build", "-p", "cgshim", "--manifest-path"])
                .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml"))
                .status()
                .unwrap()
                .success()
        );
        let shim = std::env::current_exe()
            .unwrap()
            .ancestors()
            .map(|p| p.join("libcgshim.so"))
            .find(|p| p.is_file())
            .unwrap();
        let d = directory();
        let run = d.path().join("run");
        let dev = d.path().join("dev");
        fs::create_dir(&dev).unwrap();
        std::os::unix::fs::symlink(SYSLOG_SOCKET, dev.join("log")).unwrap();
        let cgroup = d.path().join("cgroup/app.slice/native.service");
        fs::create_dir_all(&cgroup).unwrap();
        fs::write(
            cgroup.join("cgroup.procs"),
            format!("{}\n", std::process::id()),
        )
        .unwrap();
        fs::create_dir_all(run.join("systemd/journal")).unwrap();
        fs::create_dir_all(run.join("log/journal")).unwrap();
        configure_native(&run).unwrap();
        let proot = proot.unwrap();
        use std::os::unix::process::CommandExt;
        let mut command = Command::new(&proot);
        command.process_group(0);
        command
            .env("PROOT_NO_SECCOMP", "1")
            .args(["-r", "/", "-b"])
            .arg(format!("{}:/run", run.display()))
            .arg("-b")
            .arg(format!("{}:/dev", dev.display()))
            .args([
                "-b",
                "/dev/null:/dev/null",
                "-b",
                "/dev/urandom:/dev/urandom",
                "/usr/bin/env",
            ])
            .arg(format!("LD_PRELOAD={}", shim.display()))
            .arg(format!("CGSHIM_ROOT={}", d.path().join("cgroup").display()))
            .arg(format!(
                "CGSHIM_JOURNAL_UID={}",
                rustix::process::getuid().as_raw()
            ))
            .arg(native);
        struct Guard(Child);
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = rustix::process::kill_process_group(
                    rustix::process::Pid::from_child(&self.0),
                    rustix::process::Signal::KILL,
                );
                let _ = self.0.wait();
            }
        }
        let mut child = Guard(command.spawn().unwrap());
        for _ in 0..200 {
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "native journald died"
            );
            if UnixStream::connect(run.join("systemd/journal/stdout")).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let mut sender = UnixStream::connect(run.join("systemd/journal/stdout")).unwrap();
        sender
            .write_all(b"native-test\nnative.service\n6\n0\n0\n0\n0\ndroidc-native-stdout-proof\n")
            .unwrap();
        drop(sender);
        if Path::new("/usr/bin/logger").is_file() {
            let logger = Command::new(&proot)
                .env("PROOT_NO_SECCOMP", "1")
                .args(["-r", "/", "-b"])
                .arg(format!("{}:/run", run.display()))
                .arg("-b")
                .arg(format!("{}:/dev", dev.display()))
                .args([
                    "/usr/bin/logger",
                    "--tag",
                    "native-logger",
                    "droidc-native-syslog-proof",
                ])
                .output()
                .unwrap();
            assert!(
                logger.status.success(),
                "{}",
                String::from_utf8_lossy(&logger.stderr)
            );
        }
        let mut found = false;
        for _ in 0..100 {
            user_aliases(&run.join("log/journal"), rustix::process::getuid().as_raw()).unwrap();
            let output = Command::new(&proot)
                .env("PROOT_NO_SECCOMP", "1")
                .args(["-r", "/", "-b"])
                .arg(format!("{}:/run", run.display()))
                .args([
                    "/usr/bin/journalctl",
                    "--user",
                    "-u",
                    "native.service",
                    "--no-pager",
                    "-o",
                    "json",
                ])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            for line in output.stdout.split(|b| *b == b'\n') {
                if let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) {
                    if value["MESSAGE"] == "droidc-native-stdout-proof" {
                        assert_eq!(
                            value["_UID"],
                            rustix::process::getuid().as_raw().to_string()
                        );
                        assert_eq!(value["_SYSTEMD_USER_UNIT"], "native.service");
                        assert_eq!(value["_TRANSPORT"], "stdout");
                        found = true;
                    }
                }
            }
            if found {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(found, "journalctl --user did not read native unit stdout");
        drop(child);
        for _ in 0..100 {
            if UnixStream::connect(run.join("systemd/journal/stdout")).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            UnixStream::connect(run.join("systemd/journal/stdout")).is_err(),
            "native test child must not outlive proot"
        );
    }

    #[test]
    fn a_binary_field_longer_than_the_datagram_is_rejected() {
        // Found by fuzz/fuzz_targets/journal_record.rs: the length used to overflow when added.
        let mut d = b"MESSAGE\n".to_vec();
        d.extend_from_slice(&u64::MAX.to_le_bytes());
        d.extend_from_slice(b"hi\n");
        assert!(Record::parse(&d).is_none());
        let mut d = b"MESSAGE\n".to_vec();
        d.extend_from_slice(&100u64.to_le_bytes());
        d.extend_from_slice(b"short\n");
        assert!(Record::parse(&d).is_none());
    }

    #[test]
    fn datagrams_are_decoded() {
        let mut d = b"PRIORITY=4\nSYSLOG_IDENTIFIER=systemd\nMESSAGE=Started x.\n".to_vec();
        let r = Record::parse(&d).unwrap();
        assert_eq!(r.display(), "systemd: Started x.");
        assert_eq!(r.priority, 4);
        // a binary-framed field: KEY\n<len le64>data\n
        d.extend(b"MULTI\n");
        d.extend(5u64.to_le_bytes());
        d.extend(b"a\nb\nc\n");
        d.extend(b"MESSAGE=after\n");
        assert_eq!(Record::parse(&d).unwrap().message, "after");
        assert_eq!(Record::parse(b"no newline"), None);
        assert_eq!(Record::parse(b"PRIORITY=3\n"), None, "no MESSAGE");
    }

    #[test]
    fn sink_replaces_stale_socket_and_keeps_live_one() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("journal/socket");
        // stale: bound then dropped, leaving the file behind with no listener
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        drop(UnixDatagram::bind(&p).unwrap());
        // A test forking concurrently holds a copy of the fd until its child execs: wait for the
        // socket to really be gone instead of asserting it at once.
        let stale = (0..200).any(|_| {
            let gone = UnixDatagram::unbound().unwrap().connect(&p).is_err();
            if !gone {
                std::thread::sleep(Duration::from_millis(10));
            }
            gone
        });
        assert!(stale, "stale socket still accepts connections");
        start_datagram_at(&p, Arc::default());
        let c = UnixDatagram::unbound().unwrap();
        c.connect(&p).expect("sink must accept connections");
        c.send(b"hello").unwrap();
        // live: a second call leaves the working socket alone
        start_datagram_at(&p, Arc::default());
        c.send(b"again").unwrap();
    }

    /// A fake logd, and a config forwarding to it.
    fn fake_logd(dir: &Path) -> (UnixDatagram, Arc<Config>) {
        let p = dir.join("logdw");
        let server = UnixDatagram::bind(&p).unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let cfg = Config {
            print: false,
            logcat: Some(Logcat::open(&p, Level::Debug).unwrap()),
            store: None,
        };
        (server, Arc::new(cfg))
    }

    /// `(priority, tag, message)` of a logd datagram.
    fn entry(server: &UnixDatagram) -> (u8, String, String) {
        let mut buf = [0u8; 4096];
        let n = server.recv(&mut buf).unwrap();
        let body = &buf[11..n - 1];
        let mut parts = body[1..].splitn(2, |&b| b == 0);
        let tag = String::from_utf8_lossy(parts.next().unwrap()).into_owned();
        let msg = String::from_utf8_lossy(parts.next().unwrap()).into_owned();
        (body[0], tag, msg)
    }

    #[test]
    fn datagrams_reach_logcat() {
        let d = tempfile::tempdir().unwrap();
        let (logd, cfg) = fake_logd(d.path());
        let p = d.path().join("socket");
        start_datagram_at(&p, cfg);
        let c = UnixDatagram::unbound().unwrap();
        c.connect(&p).unwrap();
        c.send(b"PRIORITY=3\nSYSLOG_IDENTIFIER=gsd-color\nMESSAGE=broken\n")
            .unwrap();
        assert_eq!(entry(&logd), (6, "gsd-color".into(), "broken".into()));
    }

    #[test]
    fn unit_output_reaches_logcat_with_its_priorities() {
        let d = tempfile::tempdir().unwrap();
        let (logd, cfg) = fake_logd(d.path());
        let p = d.path().join("stdout");
        start_stream_at(&p, cfg);
        let mut c = UnixStream::connect(&p).unwrap();
        // identifier, unit, default priority, level prefix, then three forwarding flags
        c.write_all(b"gnome-shell\norg.gnome.Shell@wayland.service\n30\n1\n0\n0\n0\n")
            .unwrap();
        c.write_all(b"plain line\n<3>an error\n<9>not a prefix\n\npartial")
            .unwrap();
        drop(c);
        assert_eq!(entry(&logd), (4, "gnome-shell".into(), "plain line".into()));
        assert_eq!(entry(&logd), (6, "gnome-shell".into(), "an error".into()));
        assert_eq!(
            entry(&logd),
            (4, "gnome-shell".into(), "<9>not a prefix".into())
        );
        assert_eq!(entry(&logd), (4, "gnome-shell".into(), "partial".into()));
    }
}
