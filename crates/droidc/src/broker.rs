//! A D-Bus bus on images that ship `dbus-broker` and no `dbus-daemon` (CentOS Stream 10, AlmaLinux
//! 10, other RHEL 10 shapes).
//!
//! `dbus-broker-launch`, the usual front end, can't run here: it talks to the systemd manager on
//! start (`launcher_connect`) and hands every activation to it. So droidc does the launcher's job
//! itself. It starts `dbus-broker --controller FD` and, on that controller connection, hands it the
//! listening socket with a policy that lets every connection own and call anything (the session
//! is all one uid, as with `dbus-daemon`'s session configuration), registers a name for each
//! `.service` file it finds, and starts a service's `Exec=` when the broker asks for that name.
//!
//! The broker is spawned without a `pre_exec` hook. A hook makes Rust fork, and on x86_64 musl's
//! `fork()` is the `fork` system call, which Android's app seccomp filter refuses (the emulator saw
//! `Function not implemented` from the old launcher path). Without one, `std` uses `posix_spawn`,
//! which musl builds on `clone`. The controller socket reaches the child as an inherited fd at its
//! own number, and every program is spawned by absolute path: a `PATH` lookup with a changed
//! environment also falls back to fork.
//!
//! The controller protocol is dbus-broker's own (`src/broker/controller-dbus.c` upstream): a
//! peer-to-peer D-Bus connection with no bus daemon, so no `Hello`.

use crate::error::{Error, Result};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zbus::blocking::Connection;

const BROKER_PATH: &str = "/org/bus1/DBus/Broker";
const BROKER_IFACE: &str = "org.bus1.DBus.Broker";
const NAME_IFACE: &str = "org.bus1.DBus.Name";
const CONTROLLER_IFACE: &str = "org.bus1.DBus.Controller";
const STARTUP_FAILURE: &str = "org.bus1.DBus.Name.Error.StartupFailure";

/// How long a started service has to take its name before its activation is failed, as
/// `dbus-daemon`'s default `service_start_timeout`.
const START_TIMEOUT: Duration = Duration::from_secs(25);

/// The image's `dbus-broker`: on `PATH`, or where every distribution puts it.
pub(crate) fn find() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into());
    std::env::split_paths(&path)
        .map(|d| d.join("dbus-broker"))
        .chain(["/usr/bin/dbus-broker".into(), "/bin/dbus-broker".into()])
        .find(|p| p.is_file())
}

/// Which bus: what activated services are told (`DBUS_STARTER_BUS_TYPE`) and the address variable
/// they get.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    Session,
    System,
}

impl Scope {
    fn bus_type(self) -> &'static str {
        match self {
            Scope::Session => "session",
            Scope::System => "system",
        }
    }
    fn address_var(self) -> &'static str {
        match self {
            Scope::Session => "DBUS_SESSION_BUS_ADDRESS",
            Scope::System => "DBUS_SYSTEM_BUS_ADDRESS",
        }
    }
}

/// The session bus's service directories, in `dbus-daemon`'s order (`<standard_session_servicedirs/>`):
/// the runtime directory, the user's data directory, then each of `XDG_DATA_DIRS`.
pub(crate) fn session_service_dirs() -> Vec<PathBuf> {
    let var = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let mut dirs = Vec::new();
    if let Some(run) = var("XDG_RUNTIME_DIR") {
        dirs.push(run.join("dbus-1/services"));
    }
    match (var("XDG_DATA_HOME"), var("HOME")) {
        (Some(d), _) => dirs.push(d.join("dbus-1/services")),
        (None, Some(h)) => dirs.push(h.join(".local/share/dbus-1/services")),
        (None, None) => {}
    }
    let data = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    for d in data.split(':').filter(|d| !d.is_empty()) {
        dirs.push(Path::new(d).join("dbus-1/services"));
    }
    let share = PathBuf::from("/usr/share/dbus-1/services");
    if !dirs.contains(&share) {
        dirs.push(share);
    }
    dirs
}

/// What a `.service` file says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Service {
    pub name: String,
    pub exec: Vec<String>,
}

/// Parse the `[D-BUS Service]` group of a `.service` file. `User=` and `SystemdService=` are
/// ignored: there is one uid here and no service manager.
pub(crate) fn parse_service(text: &str) -> Option<Service> {
    let mut in_group = false;
    let (mut name, mut exec) = (None, None);
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_group = line == "[D-BUS Service]";
            continue;
        }
        if !in_group || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "Name" => name = Some(v.trim().to_string()),
                "Exec" => exec = Some(split_exec(v.trim())),
                _ => {}
            }
        }
    }
    let name = name.filter(|n| !n.is_empty())?;
    Some(Service {
        name,
        exec: exec.unwrap_or_default(),
    })
}

/// Split an `Exec=` line as `dbus-daemon` does (shell-like: quotes and backslashes, no expansion).
pub(crate) fn split_exec(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                have = true;
                for c in chars.by_ref() {
                    if c == '\'' {
                        break;
                    }
                    cur.push(c);
                }
            }
            '"' => {
                have = true;
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => match chars.next() {
                            Some(n @ ('"' | '\\' | '$' | '`')) => cur.push(n),
                            Some(n) => {
                                cur.push('\\');
                                cur.push(n);
                            }
                            None => cur.push('\\'),
                        },
                        _ => cur.push(c),
                    }
                }
            }
            '\\' => {
                have = true;
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            c if c.is_whitespace() => {
                if have {
                    out.push(std::mem::take(&mut cur));
                    have = false;
                }
            }
            c => {
                have = true;
                cur.push(c);
            }
        }
    }
    if have {
        out.push(cur);
    }
    out
}

/// Every service in `dirs`, the first file for a name winning (as `dbus-daemon` searches them).
pub(crate) fn scan(dirs: &[PathBuf]) -> BTreeMap<String, PathBuf> {
    let mut found = BTreeMap::new();
    for dir in dirs {
        let Ok(rd) = fs::read_dir(dir) else { continue };
        let mut files: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "service"))
            .collect();
        files.sort();
        for f in files {
            if let Some(svc) = fs::read_to_string(&f)
                .ok()
                .as_deref()
                .and_then(parse_service)
            {
                found.entry(svc.name).or_insert(f);
            }
        }
    }
    found
}

/// The machine id the broker reports (`GetMachineId`): `/etc/machine-id`, written first if it is
/// empty, else a random one for this bus.
fn machine_id() -> String {
    let path = Path::new(crate::supervise::MACHINE_ID);
    let _ = crate::supervise::ensure_machine_id(path);
    match fs::read_to_string(path) {
        Ok(s) if crate::supervise::is_valid_machine_id(&s) => s.trim().to_string(),
        _ => {
            use std::io::Read;
            let mut raw = [0u8; 16];
            let _ = fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut raw));
            raw[0] |= 1;
            raw.iter().map(|b| format!("{b:02x}")).collect()
        }
    }
}

type Rule = (
    bool,
    u64,
    String,
    String,
    String,
    String,
    u32,
    u32,
    u64,
    u64,
);
type Batch = (
    bool,
    u64,
    Vec<(bool, u64, bool, String)>,
    Vec<Rule>,
    Vec<Rule>,
);
type Policy = (
    Vec<(u32, Batch)>,
    Vec<(bool, u32, u32, Batch)>,
    Vec<(String, String)>,
    bool,
    String,
);

/// Everyone may connect, own any name, and send and receive anything: `dbus-daemon`'s session
/// policy. In dbus-broker's terms that is one default batch (uid `-1`) of allow rules: an own
/// prefix of "" and send/receive rules that match any destination, type and fd count.
fn allow_all(scope: Scope) -> Policy {
    let any: Rule = (
        true,
        1,
        String::new(),
        String::new(),
        String::new(),
        String::new(),
        0,
        0,
        0,
        u64::MAX,
    );
    let batch: Batch = (
        true,
        1,
        vec![(true, 1, true, String::new())],
        vec![any.clone()],
        vec![any],
    );
    (
        vec![(u32::MAX, batch)],
        Vec::new(),
        Vec::new(),
        false,
        scope.bus_type().to_string(),
    )
}

fn zerr(what: &str) -> impl Fn(zbus::Error) -> Error + '_ {
    move |e| Error::internal(format!("dbus-broker controller: {what}: {e}"))
}

/// State the controller thread keeps.
struct Controller {
    conn: Connection,
    scope: Scope,
    address: String,
    dirs: Vec<PathBuf>,
    /// Name -> (object id, `.service` file).
    names: BTreeMap<String, (usize, PathBuf)>,
    /// Object id -> name.
    ids: HashMap<usize, String>,
    /// The environment activated services start with, `UpdateActivationEnvironment` included.
    env: Arc<Mutex<BTreeMap<String, String>>>,
}

impl Controller {
    fn add_names(&mut self) -> Result<()> {
        let uid = rustix::process::getuid().as_raw();
        for (name, file) in scan(&self.dirs) {
            if let Some(entry) = self.names.get_mut(&name) {
                entry.1 = file;
                continue;
            }
            let id = self.ids.len();
            let path = format!("/org/bus1/DBus/Name/{id}");
            let obj = zbus::zvariant::ObjectPath::try_from(path.as_str())
                .map_err(|e| Error::internal(format!("{path}: {e}")))?;
            match self.conn.call_method(
                None::<&str>,
                BROKER_PATH,
                Some(BROKER_IFACE),
                "AddName",
                &(obj, name.as_str(), uid),
            ) {
                Ok(_) => {
                    self.ids.insert(id, name.clone());
                    self.names.insert(name, (id, file));
                }
                // An invalid name in someone's file must not keep the bus from starting.
                Err(e) => eprintln!("warn: dbus-broker: {name} not activatable: {e}"),
            }
        }
        Ok(())
    }

    fn reset(conn: &Connection, id: usize, serial: u64) {
        let path = format!("/org/bus1/DBus/Name/{id}");
        let call = |body: &dyn Fn() -> zbus::Result<zbus::message::Message>| {
            body().map(|_| ()).map_err(|e| e.to_string())
        };
        // dbus-broker 36 and later take a reason; earlier ones only the serial.
        let with_reason = call(&|| {
            conn.call_method(
                None::<&str>,
                path.as_str(),
                Some(NAME_IFACE),
                "Reset",
                &(serial, STARTUP_FAILURE),
            )
        });
        if with_reason.is_err() {
            let _ = call(&|| {
                conn.call_method(
                    None::<&str>,
                    path.as_str(),
                    Some(NAME_IFACE),
                    "Reset",
                    &(serial,),
                )
            });
        }
    }

    /// Start the service for name object `id`, failing activation `serial` if it can't start, exits
    /// with an error, or hasn't taken its name in `START_TIMEOUT` (a stale serial is ignored by the
    /// broker, so failing one that succeeded is harmless).
    fn activate(&self, id: usize, serial: u64) {
        let Some(name) = self.ids.get(&id) else {
            return;
        };
        let file = &self.names[name].1;
        let exec = fs::read_to_string(file)
            .ok()
            .as_deref()
            .and_then(parse_service)
            .map(|s| s.exec)
            .unwrap_or_default();
        let fail = |why: String| {
            eprintln!("warn: dbus-broker: could not activate {name}: {why}");
            Self::reset(&self.conn, id, serial);
        };
        let Some(prog) = exec.first() else {
            return fail(format!("{} has no Exec=", file.display()));
        };
        // Absolute: a PATH lookup with a changed environment makes std fork (see the module doc).
        let prog = if prog.contains('/') {
            PathBuf::from(prog)
        } else {
            match find_in_path(prog) {
                Some(p) => p,
                None => return fail(format!("{prog} not found")),
            }
        };
        let env = self.env.lock().unwrap().clone();
        let spawned = Command::new(&prog)
            .args(&exec[1..])
            .env_clear()
            .envs(env)
            .env(self.scope.address_var(), &self.address)
            .env("DBUS_STARTER_ADDRESS", &self.address)
            .env("DBUS_STARTER_BUS_TYPE", self.scope.bus_type())
            .stdin(Stdio::null())
            .spawn();
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) => return fail(format!("{}: {e}", prog.display())),
        };
        let conn = self.conn.clone();
        let name = name.clone();
        std::thread::spawn(move || {
            let start = Instant::now();
            loop {
                match child.try_wait() {
                    Ok(Some(st)) => {
                        if !st.success() {
                            eprintln!("warn: dbus-broker: {name} exited with {st}");
                            Self::reset(&conn, id, serial);
                        }
                        return;
                    }
                    Ok(None) if start.elapsed() < START_TIMEOUT => {
                        std::thread::sleep(Duration::from_millis(100))
                    }
                    Ok(None) => {
                        Self::reset(&conn, id, serial);
                        let _ = child.wait();
                        return;
                    }
                    Err(_) => return,
                }
            }
        });
    }

    fn run(mut self, messages: zbus::blocking::MessageIterator) {
        for msg in messages {
            let Ok(msg) = msg else { break };
            let hdr = msg.header();
            let member = hdr.member().map(|m| m.as_str().to_string());
            let path = hdr
                .path()
                .map(|p| p.as_str().to_string())
                .unwrap_or_default();
            match (msg.message_type(), member.as_deref()) {
                (zbus::message::Type::Signal, Some("Activate")) => {
                    let id = path
                        .strip_prefix("/org/bus1/DBus/Name/")
                        .and_then(|s| s.parse().ok());
                    if let (Some(id), Ok(serial)) = (id, msg.body().deserialize::<u64>()) {
                        self.activate(id, serial);
                    }
                }
                (zbus::message::Type::Signal, Some("SetActivationEnvironment")) => {
                    if let Ok(vars) = msg.body().deserialize::<HashMap<String, String>>() {
                        self.env.lock().unwrap().extend(vars);
                    }
                }
                (zbus::message::Type::MethodCall, Some("ReloadConfig"))
                    if hdr.interface().map(|i| i.as_str()) == Some(CONTROLLER_IFACE) =>
                {
                    if let Err(e) = self.add_names() {
                        eprintln!("warn: dbus-broker: reloading services: {e}");
                    }
                    let _ = self.conn.reply(&hdr, &());
                }
                (zbus::message::Type::MethodCall, _) => {
                    let _ = self.conn.reply_dbus_error(
                        &hdr,
                        zbus::fdo::Error::UnknownMethod("not supported by droidc".into()),
                    );
                }
                _ => {}
            }
        }
    }
}

/// The controller end of the socket pair as a peer-to-peer connection (no bus, so no `Hello`).
/// `unix_stream` is deprecated only for builds with zbus's `tokio` feature, which droidc doesn't use.
#[allow(deprecated)]
fn controller_connection(stream: UnixStream) -> zbus::Result<Connection> {
    zbus::blocking::connection::Builder::unix_stream(stream)
        .p2p()
        .auth_mechanism(zbus::AuthMechanism::External)
        .build()
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into());
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// Start `bin` (`dbus-broker`) listening on `socket` with the services in `dirs`. Returns the bus
/// address and the broker; droidc stays its controller on a thread of its own until it exits (the
/// broker stops when its controller goes away).
pub(crate) fn start(
    socket: &Path,
    bin: &Path,
    scope: Scope,
    dirs: Vec<PathBuf>,
) -> Result<(String, Child)> {
    let _ = fs::remove_file(socket);
    if let Some(parent) = socket.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| Error::internal(format!("{}: {e}", parent.display())))?;
    }
    let listener = UnixListener::bind(socket)
        .map_err(|e| Error::internal(format!("{}: {e}", socket.display())))?;
    // The broker accepts in a loop until EAGAIN on its one thread; a blocking listener stalls the
    // whole bus after the first client.
    listener.set_nonblocking(true)?;
    let address = format!("unix:path={}", socket.display());
    // Both ends close on exec; only the broker's end is opened up, just for this spawn.
    let (ours, theirs) = UnixStream::pair()?;
    rustix::io::fcntl_setfd(&theirs, rustix::io::FdFlags::empty()).map_err(std::io::Error::from)?;
    let mut base: BTreeMap<String, String> = std::env::vars().collect();
    base.remove("WAYLAND_DISPLAY");
    let spawned = Command::new(bin)
        .arg("--controller")
        .arg(theirs.as_raw_fd().to_string())
        .arg("--machine-id")
        .arg(machine_id())
        .env_clear()
        .envs(&base)
        .stdin(Stdio::null())
        .spawn();
    drop(theirs);
    let mut child = spawned.map_err(|e| Error::internal(format!("{}: {e}", bin.display())))?;
    let fail = |child: &mut Child, e: Error| {
        let _ = child.kill();
        let _ = child.wait();
        let _ = fs::remove_file(socket);
        e
    };
    let conn = match controller_connection(ours) {
        Ok(c) => c,
        Err(e) => {
            // The controller socket can close before the child's exit status is available.
            let deadline = Instant::now() + Duration::from_secs(1);
            let st = loop {
                match child.try_wait() {
                    Ok(Some(st)) => break Some(st),
                    Ok(None) => {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            break None;
                        }
                        std::thread::sleep(remaining.min(Duration::from_millis(10)));
                    }
                    Err(_) => break None,
                }
            };
            let why = match st {
                Some(st) => format!("{} exited with {st}", bin.display()),
                None => format!("connecting to {}: {e}", bin.display()),
            };
            return Err(fail(&mut child, Error::internal(why)));
        }
    };
    let mut ctl = Controller {
        conn: conn.clone(),
        scope,
        address: address.clone(),
        dirs,
        names: BTreeMap::new(),
        ids: HashMap::new(),
        env: Arc::new(Mutex::new(base)),
    };
    // Names first: nobody can ask for one before the listener is added.
    if let Err(e) = ctl.add_names() {
        return Err(fail(&mut child, e));
    }
    // Before the listener: an activation request can come as soon as it is added.
    let messages = zbus::blocking::MessageIterator::from(&conn);
    let policy = zbus::zvariant::Value::from(allow_all(scope));
    let listener_path =
        zbus::zvariant::ObjectPath::from_static_str_unchecked("/org/bus1/DBus/Listener/0");
    if let Err(e) = conn
        .call_method(
            None::<&str>,
            BROKER_PATH,
            Some(BROKER_IFACE),
            "AddListener",
            &(listener_path, zbus::zvariant::Fd::from(&listener), policy),
        )
        .map_err(zerr("AddListener"))
    {
        return Err(fail(&mut child, e));
    }
    drop(listener);
    std::thread::Builder::new()
        .name("dbus-broker controller".into())
        .spawn(move || ctl.run(messages))?;
    Ok((address, child))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes a script to run. Another process writes it: a file this one had open for writing could
    /// be held by a child that another test is just starting, and running it then fails with `ETXTBSY`.
    fn write_script(path: &Path, text: &str) {
        let status = Command::new("sh")
            .args(["-c", r#"printf %s "$2" >"$1" && chmod 755 "$1""#, "sh"])
            .arg(path)
            .arg(text)
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn exec_is_split_like_a_shell_without_expansion() {
        assert_eq!(
            split_exec(r#"/usr/bin/env FOO=1 /usr/libexec/x --opt 'a b' "c \"d\"" e\ f $HOME"#),
            [
                "/usr/bin/env",
                "FOO=1",
                "/usr/libexec/x",
                "--opt",
                "a b",
                r#"c "d""#,
                "e f",
                "$HOME"
            ]
        );
        assert_eq!(split_exec("  "), Vec::<String>::new());
        assert_eq!(split_exec("x ''"), ["x", ""]);
    }

    #[test]
    fn service_files_are_read_from_their_group() {
        let s = parse_service(
            "[Other]\nName=wrong\n[D-BUS Service]\n# c\nName=org.example.A\nExec=/bin/a -x\nUser=root\nSystemdService=a.service\n",
        )
        .unwrap();
        assert_eq!(s.name, "org.example.A");
        assert_eq!(s.exec, ["/bin/a", "-x"]);
        assert!(parse_service("[D-BUS Service]\nExec=/bin/a\n").is_none());
    }

    #[test]
    fn the_first_directory_with_a_name_wins() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(
            a.join("x.service"),
            "[D-BUS Service]\nName=org.x\nExec=/a\n",
        )
        .unwrap();
        fs::write(
            b.join("x.service"),
            "[D-BUS Service]\nName=org.x\nExec=/b\n",
        )
        .unwrap();
        fs::write(
            b.join("y.service"),
            "[D-BUS Service]\nName=org.y\nExec=/b\n",
        )
        .unwrap();
        fs::write(b.join("z.txt"), "[D-BUS Service]\nName=org.z\n").unwrap();
        let found = scan(&[a.clone(), b.clone(), d.path().join("missing")]);
        assert_eq!(found.len(), 2);
        assert_eq!(found["org.x"], a.join("x.service"));
        assert_eq!(found["org.y"], b.join("y.service"));
    }

    #[test]
    fn the_policy_has_the_brokers_signature() {
        use zbus::zvariant::Type;
        assert_eq!(
            Policy::SIGNATURE.to_string(),
            "(a(u(bta(btbs)a(btssssuutt)a(btssssuutt)))a(buu(bta(btbs)a(btssssuutt)a(btssssuutt)))a(ss)bs)"
        );
    }

    /// Needs the image's `dbus-broker` (skips without it): a client connects, owns a name, is
    /// called by another, and a `.service` file's name is started on demand.
    #[test]
    fn a_bus_with_activation() {
        let Some(bin) = find() else {
            eprintln!("skipped: no dbus-broker");
            return;
        };
        let d = tempfile::tempdir().unwrap();
        let svc = d.path().join("services");
        fs::create_dir_all(&svc).unwrap();
        let marker = d.path().join("started");
        let script = d.path().join("svc.sh");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"$DBUS_STARTER_BUS_TYPE $FROM_ENV\" > {}\nexec sleep 30\n",
                marker.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            svc.join("org.droidc.Test.service"),
            format!(
                "[D-BUS Service]\nName=org.droidc.Test\nExec={}\n",
                script.display()
            ),
        )
        .unwrap();
        fs::write(
            svc.join("org.droidc.Broken.service"),
            "[D-BUS Service]\nName=org.droidc.Broken\nExec=/bin/false\n",
        )
        .unwrap();
        let sock = d.path().join("bus");
        let (addr, mut child) = start(&sock, &bin, Scope::Session, vec![svc]).unwrap();
        let conn = zbus::blocking::connection::Builder::address(addr.as_str())
            .unwrap()
            .build()
            .unwrap();
        let dbus = zbus::blocking::fdo::DBusProxy::new(&conn).unwrap();
        dbus.request_name(
            "org.droidc.Owner".try_into().unwrap(),
            zbus::fdo::RequestNameFlags::DoNotQueue.into(),
        )
        .unwrap();
        let names: Vec<String> = dbus
            .list_names()
            .unwrap()
            .iter()
            .map(|n| n.to_string())
            .collect();
        assert!(names.contains(&"org.droidc.Owner".to_string()), "{names:?}");
        let activatable: Vec<String> = dbus
            .list_activatable_names()
            .unwrap()
            .iter()
            .map(|n| n.to_string())
            .collect();
        assert!(
            activatable.contains(&"org.droidc.Test".to_string()),
            "{activatable:?}"
        );
        // A service that exits with an error fails its activation (the broker's Reset) at once.
        let t = Instant::now();
        let e = dbus
            .start_service_by_name("org.droidc.Broken".try_into().unwrap(), 0)
            .unwrap_err();
        assert!(t.elapsed() < Duration::from_secs(10), "{e}");
        let env: HashMap<&str, &str> = [("FROM_ENV", "yes")].into();
        dbus.update_activation_environment(env).unwrap();
        // StartServiceByName only returns once the name is taken; the script never takes it, so
        // watch for the marker instead.
        let starter = conn.clone();
        std::thread::spawn(move || {
            let _ = zbus::blocking::fdo::DBusProxy::new(&starter)
                .unwrap()
                .start_service_by_name("org.droidc.Test".try_into().unwrap(), 0);
        });
        let t = Instant::now();
        while !marker.exists() && t.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(fs::read_to_string(&marker).unwrap().trim(), "session yes");
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn a_broker_that_exits_is_a_failure() {
        let d = tempfile::tempdir().unwrap();
        let bad = d.path().join("bad");
        write_script(&bad, "#!/bin/sh\nexit 1\n");
        let sock = d.path().join("bus");
        let e = start(&sock, &bad, Scope::Session, Vec::new()).unwrap_err();
        assert!(e.to_string().contains("exited with"), "{e}");
        assert!(!sock.exists());
    }

    #[test]
    fn a_broker_that_closes_its_controller_before_exiting_reports_its_status() {
        let d = tempfile::tempdir().unwrap();
        let bad = d.path().join("bad");
        // Bash's named descriptor syntax can close the inherited fd even if it is above 9.
        write_script(
            &bad,
            "#!/bin/bash\nfd=$2\nexec {fd}>&- || exit 2\nsleep 0.2\nexit 42\n",
        );
        let sock = d.path().join("bus");
        let e = start(&sock, &bad, Scope::Session, Vec::new()).unwrap_err();
        assert!(e.to_string().contains("exited with exit status: 42"), "{e}");
        assert!(!sock.exists());
    }
}
