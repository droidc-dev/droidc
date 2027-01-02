//! `droidc supervise [--session] -- cmd...`: the in-guest session supervisor (no systemd).
//!
//! Makes sure `XDG_RUNTIME_DIR` exists (0700), joins the container's session bus (kept by
//! `droidc user-services`, see `usersvc.rs`) and exports `DBUS_SESSION_BUS_ADDRESS`, runs `cmd` as a
//! child and reaps every child (including orphans
//! re-parented to us) until it exits, then exits with its status. Under proot the guest has no PID 1,
//! so orphans only come to us because we mark ourselves a child subreaper first.
//!
//! With `--session` it also starts the deployment's graphical session (see `session.rs`): a system
//! bus, the session's services, its compositor, and for `screencast` sessions `droidc bridge`.
//! The session ends when the compositor or the bridge (or the given command) exits; everything
//! else started here is stopped then.

use crate::error::{Context, Error, Result};
use crate::session::{self, Renderer, SessionSpec};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Directories everyone may write and only owners may delete from, as on any Linux host.
const TMP_DIRS: [&str; 3] = ["/tmp", "/var/tmp", "/dev/shm"];

/// Give each existing directory mode `1777`. Older droidc dropped the sticky bit on `/var/tmp`
/// when unpacking, and the launcher's binds for `/tmp` and `/dev/shm` are made with whatever mode
/// the host gave them; ssh, tmux and temp-dir checks refuse a `/tmp` that isn't `1777`.
/// Best effort: a directory we can't change is left as it is.
fn shared_tmp_dirs(dirs: &[&std::path::Path]) {
    for d in dirs {
        let Ok(md) = fs::metadata(d) else { continue };
        if md.is_dir() && md.permissions().mode() & 0o7777 != 0o1777 {
            if let Err(e) = fs::set_permissions(d, fs::Permissions::from_mode(0o1777)) {
                eprintln!("warn: could not make {} mode 1777: {e}", d.display());
            }
        }
    }
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into());
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

pub(crate) fn runtime_dir() -> Result<PathBuf> {
    let dir = match std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        Some(d) => PathBuf::from(d),
        None => {
            let uid = rustix::process::getuid().as_raw();
            let run = PathBuf::from(format!("/run/user/{uid}"));
            if fs::create_dir_all(&run).is_ok() {
                run
            } else {
                PathBuf::from(format!("/tmp/xdg-runtime-{uid}"))
            }
        }
    };
    fs::create_dir_all(&dir).context(dir.display())?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).context(dir.display())?;
    Ok(dir)
}

/// Start `dbus-daemon` with `config` listening on `socket`, `var` set to its address for what it
/// activates. Runs in the foreground so it is our child and stops with the session; returns its
/// address.
fn start_dbus(
    socket: &std::path::Path,
    bin: &std::path::Path,
    config: &std::path::Path,
    var: &str,
) -> Result<(String, Child)> {
    use std::io::BufRead;
    let _ = fs::remove_file(socket);
    if let Some(parent) = socket.parent() {
        fs::create_dir_all(parent).context(parent.display())?;
    }
    let mut child = Command::new(bin)
        .env_remove("WAYLAND_DISPLAY")
        .env(var, format!("unix:path={}", socket.display()))
        .arg(format!("--config-file={}", config.display()))
        .arg(format!("--address=unix:path={}", socket.display()))
        .arg("--nofork")
        .arg("--print-address=1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .context(bin.display())?;
    let mut addr = String::new();
    let read = std::io::BufReader::new(child.stdout.take().unwrap()).read_line(&mut addr);
    let addr = addr.trim().to_string();
    if read.is_err() || addr.is_empty() {
        let _ = child.kill();
        let st = child.wait()?;
        return Err(Error::internal(format!(
            "dbus-daemon exited with {st} before printing its address"
        )));
    }
    // The address is printed before the daemon finishes starting; if it then dies (e.g. SELinux
    // AVC init denied) the socket never accepts connections.
    std::thread::sleep(Duration::from_millis(250));
    if let Some(st) = child.try_wait()? {
        return Err(Error::internal(format!(
            "dbus-daemon exited with {st} after printing its address"
        )));
    }
    Ok((addr, child))
}

/// A bus on `socket`, exported as `var`. `dbus-daemon` first, as most images ship it; on images
/// with only dbus-broker (RHEL 10 and its rebuilds), `dbus-broker` itself with droidc as its
/// controller (see `broker.rs`): `dbus-broker-launch` hands activation to systemd and can't run
/// here (#173, #194). Best effort.
fn start_bus(socket: &std::path::Path, scope: &str, var: &str) -> Option<Child> {
    // Another supervisor (a terminal next to the desktop) may own a live bus here: share it rather
    // than replacing the socket under its clients.
    if std::os::unix::net::UnixStream::connect(socket).is_ok() {
        std::env::set_var(var, format!("unix:path={}", socket.display()));
        return None;
    }
    let system = scope == "system";
    let started = if let Some(bin) = find_in_path("dbus-daemon") {
        // The system configuration switches to the `dbus` user, which an app uid can't: the system
        // bus gets a configuration of its own (see `system_bus_config`), the session bus the image's.
        let config = if system {
            system_bus_config(socket, std::path::Path::new(SYSTEM_SERVICES_DIR))
        } else {
            Ok(std::path::PathBuf::from("/usr/share/dbus-1/session.conf"))
        };
        config.and_then(|config| start_dbus(socket, &bin, &config, var))
    } else if let Some(bin) = crate::broker::find() {
        let (kind, dirs) = if system {
            (
                crate::broker::Scope::System,
                system_services(socket, std::path::Path::new(SYSTEM_SERVICES_DIR)).map(|d| vec![d]),
            )
        } else {
            (
                crate::broker::Scope::Session,
                Ok(crate::broker::session_service_dirs()),
            )
        };
        dirs.and_then(|dirs| crate::broker::start(socket, &bin, kind, dirs))
    } else {
        Err(Error::not_found(
            "the image has neither dbus-daemon nor dbus-broker",
        ))
    };
    match started {
        Ok((addr, child)) => {
            std::env::set_var(var, addr);
            Some(child)
        }
        Err(e) => {
            eprintln!("warn: could not start the {scope} bus: {e}");
            None
        }
    }
}

/// The image's system bus services, of which `SYSTEM_ACTIVATABLE` may be started on demand.
const SYSTEM_SERVICES_DIR: &str = "/usr/share/dbus-1/system-services";

/// System services the system bus here starts when first called, as the user like everything else.
/// Only these: the rest of the image's system services (NetworkManager, udisks, accounts-daemon, the
/// real polkitd...) expect root and a system manager, and would start broken on the first client
/// that asks. `flatpak-system-helper` deploys into the system installation for the user's own
/// `flatpak install` and Bazaar (it asks `droidc polkit`, see `polkit.rs`).
///
/// Each comes with environment its `Exec=` gets. The helper's: no RevokeFS, a FUSE mount the app can't
/// make (`fusermount3` is refused), so Flatpak falls back to pulling into a child repo as the user
/// and handing it to the helper, checked by its GPG signatures.
const SYSTEM_ACTIVATABLE: [(&str, &[&str]); 1] = [(
    "org.freedesktop.Flatpak.SystemHelper",
    &["FLATPAK_DISABLE_REVOKEFS=1"],
)];

/// The system bus's service directory beside `socket`: copies of the image's `.service` files for
/// `SYSTEM_ACTIVATABLE` from `services`, without `User=` and `SystemdService=` and with their
/// environment put in front of `Exec=` through `/usr/bin/env`. Returns its path.
fn system_services(
    socket: &std::path::Path,
    services: &std::path::Path,
) -> Result<std::path::PathBuf> {
    let dir = socket
        .parent()
        .ok_or_else(|| Error::invalid("system bus socket has no directory"))?;
    fs::create_dir_all(dir).context(dir.display())?;
    let svc_dir = dir.join("droidc-system-services");
    let _ = fs::remove_dir_all(&svc_dir);
    fs::create_dir_all(&svc_dir).context(svc_dir.display())?;
    for (name, env) in SYSTEM_ACTIVATABLE {
        let file = format!("{name}.service");
        let Ok(text) = fs::read_to_string(services.join(&file)) else {
            continue;
        };
        let kept: String = text
            .lines()
            .filter(|l| {
                let k = l.split('=').next().unwrap_or("").trim();
                k != "User" && k != "SystemdService"
            })
            .map(|l| match l.trim_start().strip_prefix("Exec=") {
                Some(cmd) if !env.is_empty() => {
                    format!("Exec=/usr/bin/env {} {}\n", env.join(" "), cmd.trim_start())
                }
                _ => format!("{l}\n"),
            })
            .collect();
        fs::write(svc_dir.join(&file), kept).context(&file)?;
    }
    Ok(svc_dir)
}

/// Writes the configuration of the system bus on `socket` beside it: a session-style policy
/// (everyone may own and call anything; it is all one uid), typed `system` so activated services get
/// `DBUS_SYSTEM_BUS_ADDRESS`, and a service directory with copies of the image's `.service` files for
/// `SYSTEM_ACTIVATABLE` from `services`, without `User=` (only a setuid launch helper could honour it)
/// and `SystemdService=` (there is no system manager), and with their environment put in front of
/// `Exec=` through `/usr/bin/env`. Returns the configuration's path.
fn system_bus_config(
    socket: &std::path::Path,
    services: &std::path::Path,
) -> Result<std::path::PathBuf> {
    let svc_dir = system_services(socket, services)?;
    let dir = socket
        .parent()
        .ok_or_else(|| Error::invalid("system bus socket has no directory"))?;
    let config = dir.join("droidc-system.conf");
    let xml = format!(
        r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<!-- Written by droidc (supervise.rs, system_bus_config). -->
<busconfig>
  <type>system</type>
  <keep_umask/>
  <listen>unix:path={}</listen>
  <auth>EXTERNAL</auth>
  <servicedir>{}</servicedir>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
        socket.display(),
        svc_dir.display()
    );
    fs::write(&config, xml).context(config.display())?;
    Ok(config)
}

pub(crate) const MACHINE_ID: &str = "/etc/machine-id";

pub(crate) fn is_valid_machine_id(s: &str) -> bool {
    let s = s.trim();
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()) && s.bytes().any(|b| b != b'0')
}

/// bootc images ship `/etc/machine-id` empty (or `uninitialized`) and rely on first boot to fill it
/// in. There is no first boot here, and `sd_id128_get_machine` (dbus-broker-launch, systemd tools)
/// fails with ENOMEDIUM until it is set. Generate a random id once; it is per-installation state,
/// so droidc's `/etc` merge keeps it across upgrades. Returns whether it wrote the file.
pub(crate) fn ensure_machine_id(path: &std::path::Path) -> std::io::Result<bool> {
    use std::io::Read;
    match fs::read_to_string(path) {
        Ok(cur) if is_valid_machine_id(&cur) => return Ok(false),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut raw = [0u8; 16];
    fs::File::open("/dev/urandom")?.read_exact(&mut raw)?;
    let id: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    fs::write(path, format!("{id}\n"))?;
    Ok(true)
}

fn start_session_bus(dir: &std::path::Path) -> Option<Child> {
    start_bus(&dir.join("bus"), "user", "DBUS_SESSION_BUS_ADDRESS")
}

/// Options for [`supervise_with`]. `session: None` is the plain `supervise -- cmd` behaviour.
#[derive(Debug, Default)]
pub struct Opts {
    pub session: Option<SessionOpts>,
    pub systemd: SystemdMode,
}

/// Whether the image's own `systemd --user` runs the session services (on the cgroup shim, see
/// `crates/cgshim`) instead of a bare `dbus-daemon`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum SystemdMode {
    /// Never: `dbus-daemon` and the session's own services (the default while this is proven)
    #[default]
    Off,
    /// When the image has systemd and the shim is installed; otherwise as `off`
    Auto,
    /// Always; fail when systemd or the shim is missing
    On,
}

const SYSTEMD: &str = "/usr/lib/systemd/systemd";
const USER_UNITS: &str = "/usr/lib/systemd/user";
const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const DEFAULT_SHIM: &str = "/usr/lib/droidc/cgshim.so";
const CGROUP2_MAGIC: i64 = 0x6367_7270;
/// The cgroup files systemd opens in the root of the tree (real cgroupfs has them itself).
const CGROUP_ROOT_FILES: [&str; 5] = [
    "cgroup.procs",
    "cgroup.controllers",
    "cgroup.subtree_control",
    "cgroup.events",
    "cgroup.type",
];

/// The network-interface shim (`crates/ifshim`, DROIDC_IFSHIM; empty turns it off): answers
/// `getifaddrs`/`if_nameindex` from ioctls when the sandbox refuses glibc's netlink socket.
pub(crate) const DEFAULT_IFSHIM: &str = "/usr/lib/droidc/ifshim.so";

/// The USB shim (`crates/usbshim`, DROIDC_USBSHIM; empty turns it off): an open of a placeholder
/// `/dev/bus/usb` node the host wrote gets the usbfs fd Android granted (docs/design/usb.md).
const DEFAULT_USBSHIM: &str = "/usr/lib/droidc/usbshim.so";

/// The Flatpak identity shim (`crates/procshim`, DROIDC_PROCSHIM; empty turns it off): the portals and
/// the shell read `/proc/PID/root/.flatpak-info` to learn which app a process is, which only the
/// spawn-server knows of a sandbox it started (#344).
const DEFAULT_PROCSHIM: &str = "/usr/lib/droidc/procshim.so";

/// The udmabuf shim (`crates/bufshim`, DROIDC_BUFSHIM; empty turns it off): where there is no
/// `/dev/udmabuf`, software Vulkan's images are handed out as the memfds they are, so a nested
/// compositor (gamescope) starts without a GPU.
const DEFAULT_BUFSHIM: &str = "/usr/lib/droidc/bufshim.so";

/// The OpenXR runtime for the guest's apps (`crates/xrshim`, DROIDC_XRSHIM; empty turns it off).
/// Offered only when the host says where it listens for one (`DROIDC_XR_SOCKET`).
const DEFAULT_XRSHIM: &str = "/usr/lib/droidc/xrshim.so";

/// The manifest an OpenXR loader reads to find its runtime (`XR_RUNTIME_JSON`).
fn openxr_manifest(library: &std::path::Path) -> String {
    serde_json::json!({
        "file_format_version": "1.0.0",
        "runtime": { "name": "droidc xrshim", "library_path": library },
    })
    .to_string()
}

/// Points the guest's OpenXR loaders at the host's headset: writes the runtime's manifest into
/// `dir` and names it in `XR_RUNTIME_JSON`, for everything this supervisor starts. Not when the
/// host offers no headset, the library isn't installed, or the image chose a runtime itself.
fn offer_openxr(dir: &std::path::Path) {
    if std::env::var_os("DROIDC_XR_SOCKET").is_none_or(|s| s.is_empty())
        || std::env::var_os("XR_RUNTIME_JSON").is_some()
    {
        return;
    }
    let library = match std::env::var_os("DROIDC_XRSHIM") {
        Some(v) if v.is_empty() => return,
        Some(v) => PathBuf::from(v),
        None => PathBuf::from(DEFAULT_XRSHIM),
    };
    if !library.is_file() {
        return;
    }
    let manifest = dir.join("droidc-openxr.json");
    match fs::write(&manifest, openxr_manifest(&library)) {
        Ok(()) => std::env::set_var("XR_RUNTIME_JSON", &manifest),
        Err(e) => eprintln!("warn: could not write {}: {e}", manifest.display()),
    }
}

/// `shim` in front of an existing `LD_PRELOAD` list, once.
fn prepend_preload(shim: &std::path::Path, existing: Option<&str>) -> String {
    let shim = shim.display().to_string();
    match existing.filter(|p| !p.is_empty()) {
        Some(p) if p.split([':', ' ']).any(|e| e == shim) => p.to_string(),
        Some(p) => format!("{shim}:{p}"),
        None => shim,
    }
}

/// The `PT_INTERP` path of a 64-bit little-endian ELF executable (`None` for anything else).
fn elf_interp(bytes: &[u8]) -> Option<String> {
    let u16_at = |o: usize| Some(u16::from_le_bytes(bytes.get(o..o + 2)?.try_into().ok()?));
    let u32_at = |o: usize| Some(u32::from_le_bytes(bytes.get(o..o + 4)?.try_into().ok()?));
    let u64_at = |o: usize| Some(u64::from_le_bytes(bytes.get(o..o + 8)?.try_into().ok()?));
    // ELFCLASS64, ELFDATA2LSB
    if bytes.get(..6)? != b"\x7fELF\x02\x01" {
        return None;
    }
    let (phoff, phentsize, phnum) = (
        u64_at(0x20)? as usize,
        u16_at(0x36)? as usize,
        u16_at(0x38)?,
    );
    (0..phnum as usize).find_map(|i| {
        let ph = phoff.checked_add(i.checked_mul(phentsize)?)?;
        if u32_at(ph)? != 3 {
            return None; // not PT_INTERP
        }
        let (off, len) = (u64_at(ph + 8)? as usize, u64_at(ph + 32)? as usize);
        let raw = bytes.get(off..off.checked_add(len)?)?;
        let end = raw.iter().position(|b| *b == 0).unwrap_or(raw.len());
        Some(String::from_utf8_lossy(&raw[..end]).into_owned())
    })
}

/// Whether `exe` runs on glibc's dynamic loader. A glibc library preloaded into a musl process
/// stops it from starting, so the shim goes in only when the guest's shell is glibc's. A loader
/// named `ld-linux*` that is really musl (Alpine's gcompat) resolves to `ld-musl*`.
pub(crate) fn runs_on_glibc(exe: &std::path::Path) -> bool {
    let Ok(bytes) = fs::read(exe) else {
        return false;
    };
    let Some(interp) = elf_interp(&bytes) else {
        return false;
    };
    let real = fs::canonicalize(&interp).unwrap_or_else(|_| PathBuf::from(&interp));
    real.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("ld-linux"))
}

/// Puts the guest shims (network interfaces, USB, udmabuf, Flatpak identity) in front of everything this
/// supervisor starts (the shell, the buses, the session), when they are installed and the guest is glibc.
/// Done in our own environment rather than proot's: proot itself is a bionic binary.
fn preload_shims() {
    if !runs_on_glibc(std::path::Path::new("/bin/sh")) {
        return;
    }
    let mut usb = false;
    for (var, default) in [
        ("DROIDC_BUFSHIM", DEFAULT_BUFSHIM),
        ("DROIDC_USBSHIM", DEFAULT_USBSHIM),
        ("DROIDC_IFSHIM", DEFAULT_IFSHIM),
        ("DROIDC_PROCSHIM", DEFAULT_PROCSHIM),
    ] {
        let shim = match std::env::var_os(var) {
            Some(v) if v.is_empty() => continue,
            Some(v) => PathBuf::from(v),
            None => PathBuf::from(default),
        };
        if !shim.is_file() {
            continue;
        }
        usb |= var == "DROIDC_USBSHIM";
        let preload = prepend_preload(&shim, std::env::var("LD_PRELOAD").ok().as_deref());
        std::env::set_var("LD_PRELOAD", preload);
    }
    // adb's libusb backend needs a hotplug netlink socket the sandbox may refuse; its own usbfs
    // backend reads only what the shim and the host's device trees provide.
    if usb && std::env::var_os("ADB_LIBUSB").is_none() {
        std::env::set_var("ADB_LIBUSB", "0");
    }
}

/// The shim to preload into `systemd --user`, when `mode` and the guest allow it.
fn resolve_systemd(
    mode: SystemdMode,
    systemd: &std::path::Path,
    shim: &std::path::Path,
) -> Result<Option<PathBuf>> {
    let present = systemd.is_file() && shim.is_file();
    match (mode, present) {
        (SystemdMode::Off, _) => Ok(None),
        (SystemdMode::Auto, false) => Ok(None),
        (_, true) => Ok(Some(shim.to_path_buf())),
        (SystemdMode::On, false) => Err(Error::not_found(format!(
            "--systemd=on needs {} and the cgroup shim {} (DROIDC_CGSHIM)",
            systemd.display(),
            shim.display()
        ))),
    }
}

/// What `systemd --user` insists on before it starts: `/run/systemd/system` (its `sd_booted()`
/// test) and a cgroup tree it can write. Without a real cgroup2 mount the tree is a plain directory
/// that needs the root `cgroup.*` files a kernel would provide.
/// Returns whether the tree is the fake one (a real cgroup2 mount needs no accounting).
fn prepare_systemd(run: &std::path::Path, cgroup: &std::path::Path) -> Result<bool> {
    let sys = run.join("systemd/system");
    fs::create_dir_all(&sys).context(sys.display())?;
    // `f_type`'s width and signedness differ by target (x86_64 glibc i64, aarch64 musl u32, ...).
    #[allow(clippy::unnecessary_cast)]
    let real = rustix::fs::statfs(cgroup)
        .map(|s| s.f_type as i64 == CGROUP2_MAGIC)
        .unwrap_or(false);
    if real {
        return Ok(false);
    }
    fs::create_dir_all(cgroup).context(cgroup.display())?;
    for f in CGROUP_ROOT_FILES {
        let p = cgroup.join(f);
        if !p.exists() {
            fs::write(&p, "").context(p.display())?;
        }
    }
    Ok(true)
}

/// A socket left by an earlier session. `wait_for_socket` would take a bus that is still answering (a
/// session being torn down) for the new one, and the bridge then dies with "Connection reset by peer"
/// when it goes. Wait up to `wait` for a listener to go away, and remove the socket file once nothing
/// answers. False when something still listens at the end: another live session's bus, left alone.
fn retire_stale_socket(path: &std::path::Path, wait: Duration) -> bool {
    let deadline = std::time::Instant::now() + wait;
    loop {
        match UnixStream::connect(path) {
            Ok(_) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(100))
            }
            Ok(_) => return false,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
            Err(_) => {
                let _ = fs::remove_file(path);
                return true;
            }
        }
    }
}

/// What an earlier user manager left under `$XDG_RUNTIME_DIR` that the next one must not trust: its
/// generated units (a second run logs "Failed to create unit file ... File exists" for each) and its
/// transient units. `systemd/user` (the overrides droidc writes) and `systemd/system` are kept.
fn clear_stale_manager_state(runtime: &std::path::Path) {
    let base = runtime.join("systemd");
    for d in [
        "generator",
        "generator.early",
        "generator.late",
        "transient",
    ] {
        let _ = fs::remove_dir_all(base.join(d));
    }
}

/// Why `ld.so` might not be able to preload the shim: it only says "cannot open shared object file".
/// Opens it the same way and reports the OS error, with the process's open descriptors and their limit
/// (a leak across sessions would show here). Printed only when the open fails, or under `CGSHIM_TRACE`.
fn explain_shim_access(shim: &std::path::Path) {
    let opened = fs::File::open(shim);
    if opened.is_ok() && std::env::var_os("CGSHIM_TRACE").is_none() {
        return;
    }
    let fds = fs::read_dir("/proc/self/fd")
        .map(|d| d.count())
        .unwrap_or(0);
    let limit = rustix::process::getrlimit(rustix::process::Resource::Nofile);
    let dir = shim.parent().map(|p| fs::read_dir(p).map(|d| d.count()));
    match opened {
        Ok(_) => eprintln!(
            "note: shim {} opens (fds={fds}, nofile={:?})",
            shim.display(),
            limit.current
        ),
        Err(e) => eprintln!(
            "warn: cannot open the shim {}: {e} (fds={fds}, nofile={:?}, dir entries={dir:?})",
            shim.display(),
            limit.current
        ),
    }
}

/// Runs `prog args` with the shim preloaded, `LD_DEBUG=files` and `LD_SHOW_AUXV=1`, the way `systemd --user` is
/// started, and prints what `ld.so` says plus the auxiliary vector lines that decide "secure execution"
/// (`AT_SECURE`, the uids), to see why a preload fails for one program and not another. Up to `tries` times,
/// stopping at the first clean run. Only under `CGSHIM_TRACE`.
fn probe_preload(shim: &std::path::Path, prog: &str, args: &[&str], tries: u32) {
    if std::env::var_os("CGSHIM_TRACE").is_none() {
        return;
    }
    for n in 1..=tries {
        let out = Command::new(prog)
            .args(args)
            .env("LD_PRELOAD", shim)
            .env("LD_DEBUG", "files")
            .env("LD_SHOW_AUXV", "1")
            .stdin(Stdio::null())
            .output();
        match out {
            Ok(o) => {
                let text = String::from_utf8_lossy(&o.stderr);
                let failed = text.contains("cannot be preloaded");
                let shown: String = text
                    .lines()
                    .filter(|l| {
                        failed
                            || [
                                "AT_SECURE",
                                "AT_UID",
                                "AT_EUID",
                                "AT_GID",
                                "AT_EGID",
                                "cgshim",
                            ]
                            .iter()
                            .any(|k| l.contains(k))
                    })
                    .map(str::trim)
                    .take(14)
                    .collect::<Vec<_>>()
                    .join(" | ");
                eprintln!(
                    "note: preload probe {prog} {n}/{tries}: {} {shown}",
                    if failed { "FAILED" } else { "ok" }
                );
                if !failed {
                    return;
                }
            }
            Err(e) => {
                eprintln!("note: preload probe {prog} {n}/{tries}: could not run: {e}");
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// The user manager has no gnome-session to bring `graphical-session.target` up, and the portal
/// (`xdg-desktop-portal.service`) requires it: without it every GTK app waits out a D-Bus timeout asking
/// for portal settings (a minute and a half for a window) and Ptyxis cannot start its agent. This unit
/// pulls the target in once started (it is refused as a manual start itself, not as a dependency).
const GRAPHICAL_TARGET: &str = "droidc-graphical-session.target";

/// Whether the session's command runs gnome-session, itself or through `phosh-session`, whose compositor
/// starts it. gnome-session brings `graphical-session.target` up itself and aborts with "A graphical
/// session is already running!" when it is up before (#349), so droidc must not start it there.
fn runs_gnome_session(exec: &[String]) -> bool {
    exec.iter()
        .flat_map(|a| a.split_whitespace())
        .filter_map(|w| w.trim_matches(['\'', '"', ';']).rsplit('/').next())
        .any(|w| matches!(w, "gnome-session" | "phosh-session"))
}

fn graphical_target_unit() -> &'static str {
    // The pre-target already orders itself before graphical-session.target.
    "[Unit]\nDescription=droidc graphical session\nWants=graphical-session-pre.target\nWants=graphical-session.target\nBefore=graphical-session.target\nPropagatesStopTo=graphical-session.target graphical-session-pre.target\n"
}

fn write_graphical_target(runtime: &std::path::Path) -> bool {
    let dest = runtime.join("systemd/user");
    fs::create_dir_all(&dest).is_ok()
        && fs::write(dest.join(GRAPHICAL_TARGET), graphical_target_unit()).is_ok()
}

const PORTAL_BACKENDS: [&str; 2] = [
    "xdg-desktop-portal-gnome.service",
    "xdg-desktop-portal-gtk.service",
];

/// The portal frontend. It exits with status 1 when the document portal can't answer (host-link, which
/// serves it without FUSE, is not up yet), and each client call for it activates it again. At
/// systemd's default of five starts in ten seconds the unit then gives up for good, and no later call
/// can start it: every GTK app waits out its 25 s D-Bus call timeout on each portal call during init
/// (#305). With no limit a start after host-link is up works; host-link also starts a failed portal
/// itself (see `host_link::restart_portal`). [`crate::portal_start`] tells the bus of a start that fails,
/// which systemd doesn't. Where droidc's store
/// stands in for the document portal, the keeper serves it before any session starts (see
/// [`UserServices::serve_documents`]), so the frontend can start before host-link too; these remain
/// for a keeper that could not.
const PORTAL_FRONTEND: &str = "xdg-desktop-portal.service";

const PORTAL_FRONTEND_DROPIN: &str = "droidc-no-start-limit.conf";

const PORTAL_FRONTEND_UNIT: &str = "[Unit]\nStartLimitIntervalSec=0\n";

/// Has the session bus learn at once when a portal can't start (see [`crate::portal_start`]).
fn offer_portals(runtime: &std::path::Path) -> Result<()> {
    let droidc = std::env::current_exe().context("droidc's own path")?;
    crate::portal_start::offer(runtime, &crate::data_dirs::search(), &droidc)?;
    offer_bundled_portal(runtime)
}

/// Has the session bus start the host's portal where the image has none (see [`crate::portal_bundle`]).
fn offer_bundled_portal(runtime: &std::path::Path) -> Result<()> {
    let droidc = std::env::current_exe().context("droidc's own path")?;
    let bundle = crate::portal_bundle::file().is_some();
    if crate::portal_bundle::offer(runtime, &crate::data_dirs::search(), &droidc, bundle)? {
        eprintln!("note: the image has no desktop portal; the host's stands in");
    }
    Ok(())
}

/// Has a portal that started before there was a display find the one an app on its own comes with (see
/// [`crate::portal_start::display_is_up`]).
fn portals_see_the_display(runtime: &std::path::Path) {
    if crate::portal_start::display_is_up(runtime, zbus::blocking::Connection::session) {
        eprintln!("note: started the desktop portal again, now that there is a display");
    }
}

/// Names the image's desktop to what the bus and the user manager start outside a session, where the
/// portal finds no backend without it (see [`crate::portal_start::needs_desktop`]). A session names its
/// own as it starts.
pub(crate) fn name_portal_desktop(desktop: Option<String>) {
    let unset = std::env::var_os("XDG_CURRENT_DESKTOP").is_none_or(|v| v.is_empty());
    if let Some(d) =
        desktop.filter(|_| unset && crate::portal_start::needs_desktop(&crate::data_dirs::search()))
    {
        std::env::set_var("XDG_CURRENT_DESKTOP", d);
    }
}

/// A keeper also serves headless terminals. D-Bus activation must skip display-dependent backends
/// until a session supplies its display, and stop them when that session ends.
fn configure_user_units(
    runtime: &std::path::Path,
    fake_cgroup: bool,
    fuse_available: bool,
) -> Result<()> {
    let dest = runtime.join("systemd/user");
    fs::create_dir_all(&dest).context(dest.display())?;
    for (name, unsupported) in [
        ("podman-auto-update.timer", fake_cgroup),
        ("podman-auto-update.service", fake_cgroup),
        ("xdg-document-portal.service", !fuse_available),
        // gnome-session's logout ends by restarting the user bus, which here is the container's: its
        // terminals and droidc's own services are on it too.
        ("gnome-session-restart-dbus.service", true),
    ] {
        let at = dest.join(name);
        let marker = runtime.join("droidc/masked-units").join(name);
        if unsupported {
            // A user's existing runtime mask or replacement unit is theirs, not ours to undo.
            if fs::symlink_metadata(&at).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
                fs::create_dir_all(marker.parent().expect("mask directory"))
                    .context(marker.display())?;
                if !marker.exists() {
                    fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&marker)
                        .context(marker.display())?;
                }
                if mask_units(runtime, &[name.to_string()]) != 1 {
                    let _ = fs::remove_file(&marker);
                    return Err(Error::internal(format!("could not mask {}", at.display())));
                }
            }
        } else if marker.is_file() {
            if fs::read_link(&at).is_ok_and(|p| p == std::path::Path::new("/dev/null")) {
                fs::remove_file(&at).context(at.display())?;
            }
            fs::remove_file(&marker).context(marker.display())?;
        }
    }
    for name in PORTAL_BACKENDS {
        let dropin = dest.join(format!("{name}.d"));
        fs::create_dir_all(&dropin).context(dropin.display())?;
        let at = dropin.join("droidc-graphical-session.conf");
        fs::write(
            &at,
            "[Unit]\nAfter=graphical-session.target\nPartOf=graphical-session.target\n\
             ConditionEnvironment=|WAYLAND_DISPLAY\nConditionEnvironment=|DISPLAY\n",
        )
        .context(at.display())?;
    }
    let dropin = dest.join(format!("{PORTAL_FRONTEND}.d"));
    fs::create_dir_all(&dropin).context(dropin.display())?;
    let at = dropin.join(PORTAL_FRONTEND_DROPIN);
    fs::write(&at, PORTAL_FRONTEND_UNIT).context(at.display())?;
    Ok(())
}

/// Unit files the user manager reads from `$XDG_RUNTIME_DIR/systemd/user`, which outrank the image's own
/// (`/usr/lib/systemd/user`). Images that ship `dbus-broker` as the bus (Bluefin, CentOS bootc, Pinniped
/// OS) also ship `dbus-daemon`; `dbus-broker-launch` can't run here (`launcher_connect` fails with
/// `ENOENT` or `ENOMEDIUM` on every start), so the bus is `dbus-daemon` whenever the image has it.
///
/// Two layers, because `/etc/systemd/user` outranks this directory: an image whose preset made
/// `/etc/systemd/user/dbus.service` an alias of `dbus-broker.service` (Fedora's dbus-broker does) keeps
/// that alias whatever is linked here. So beside the aliases (when the image ships
/// `dbus-daemon.service`), a drop-in under both names replaces the command of whichever unit they
/// load; drop-ins apply by every name of a unit, from every directory. The drop-in alone is enough
/// for an image with no `dbus-daemon.service` of its own.
/// `Err` says why the image's bus unit is left as it is.
fn prefer_dbus_daemon(
    runtime: &std::path::Path,
    unit_dir: &std::path::Path,
) -> std::result::Result<(), String> {
    let bin = dbus_daemon_bin().ok_or("the image has no dbus-daemon")?;
    let dest = runtime.join("systemd/user");
    fs::create_dir_all(&dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    let daemon_unit = unit_dir.join("dbus-daemon.service");
    if daemon_unit.is_file() {
        // Both names: the image's dbus.socket may say `Service=dbus-broker.service`, so masking that
        // one makes the socket refuse to start. A symlink to a unit file of another name is an alias.
        for name in ["dbus.service", "dbus-broker.service"] {
            let at = dest.join(name);
            let _ = fs::remove_file(&at);
            std::os::unix::fs::symlink(&daemon_unit, &at)
                .map_err(|e| format!("{}: {e}", at.display()))?;
        }
    }
    for name in ["dbus.service", "dbus-broker.service"] {
        let d = dest.join(format!("{name}.d"));
        fs::create_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
        let at = d.join(DBUS_DAEMON_DROPIN);
        fs::write(&at, dbus_daemon_dropin(&bin)).map_err(|e| format!("{}: {e}", at.display()))?;
    }
    Ok(())
}

const DBUS_DAEMON_DROPIN: &str = "droidc-dbus-daemon.conf";

/// The image's `dbus-daemon`: on `PATH`, or where every distribution puts it.
fn dbus_daemon_bin() -> Option<PathBuf> {
    find_in_path("dbus-daemon").or_else(|| {
        ["/usr/bin/dbus-daemon", "/bin/dbus-daemon"]
            .iter()
            .map(PathBuf::from)
            .find(|p| p.is_file())
    })
}

/// The command of upstream's `dbus-daemon.service` (user scope), on the socket `dbus.socket` hands it.
/// `Type=simple`: `dbus-broker.service` is `Type=notify`, and `dbus-daemon` never notifies.
fn dbus_daemon_dropin(bin: &std::path::Path) -> String {
    format!(
        "# Written by droidc: dbus-broker-launch can't run under proot, so dbus-daemon is the bus.\n\
         [Service]\nType=simple\nExecStart=\nExecStart={} --session --address=systemd: --nofork \
         --nopidfile --systemd-activation --syslog-only\n",
        bin.display()
    )
}

/// How long the session bus may take to answer its first client: the socket's unit starts the bus
/// on that connection, and under proot a start is slow. A healthy bus answers well within it.
const BUS_ANSWER_TIMEOUT: Duration = Duration::from_secs(30);

/// Whether a D-Bus daemon answers on `socket`: any reply to the authentication greeting. A socket that
/// `systemd --user` holds for a bus unit that failed accepts the connection and never replies, so
/// clients hang rather than fail.
fn bus_answers(socket: &std::path::Path, timeout: Duration) -> bool {
    use std::io::{Read, Write};
    let Ok(mut s) = UnixStream::connect(socket) else {
        return false;
    };
    let deadline = std::time::Instant::now() + timeout;
    let uid = rustix::process::getuid().as_raw().to_string();
    let hex: String = uid.bytes().map(|b| format!("{b:02x}")).collect();
    let _ = s.set_write_timeout(Some(timeout));
    if s.write_all(format!("\0AUTH EXTERNAL {hex}\r\n").as_bytes())
        .is_err()
    {
        return false;
    }
    let mut buf = [0u8; 64];
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() || s.set_read_timeout(Some(left)).is_err() {
            return false;
        }
        match s.read(&mut buf) {
            // "OK <guid>" or "REJECTED <mechanisms>": either way a bus is there.
            Ok(n) if n > 0 => return true,
            Ok(_) => return false,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
}

/// The image's own units for the session services droidc runs itself. The graphical session's
/// `services` (PipeWire and WirePlumber for Selkie) are started by droidc with the environment the host
/// compositor arrangement needs: PipeWire's access module runs a Flatpak check through
/// `/proc/<pid>/root`, which Android hides, and restricts every client to nothing unless it uses the
/// manager socket. The image's socket-activated `pipewire.service` does not give that (Mutter's
/// screen-cast stream never appears), so under `systemd --user` these units are masked and droidc's
/// copies run, exactly as without systemd. `pipewire-pulse` needs `pipewire`, so it goes with it.
/// A service that is a shell wrapper (`sh -c '... exec pipewire -c "$c"'`, as Selkie's is) stands for
/// the programs its script `exec`s: masking `sh.service` would leave the image's PipeWire to race it.
fn units_replaced_by_services(services: &[Vec<String>]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut add = |base: &str| {
        for suffix in ["service", "socket"] {
            let unit = format!("{base}.{suffix}");
            if !names.contains(&unit) {
                names.push(unit);
            }
        }
    };
    for svc in services {
        for base in service_programs(svc) {
            add(&base);
            if base == "pipewire" {
                add("pipewire-pulse");
            }
        }
    }
    names
}

/// The base names of the programs a session service runs: its own, or for a shell wrapper
/// (`sh -c <script>`), each program its script `exec`s.
fn service_programs(svc: &[String]) -> Vec<String> {
    let base = |a: &str| {
        std::path::Path::new(a.trim_matches(|c| c == '"' || c == '\''))
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .map(str::to_string)
    };
    let Some(first) = svc.first().and_then(|a| base(a)) else {
        return Vec::new();
    };
    let shell = matches!(first.as_str(), "sh" | "bash" | "dash" | "ash");
    let Some(script) = svc
        .get(2)
        .filter(|_| shell && svc.get(1).map(String::as_str) == Some("-c"))
    else {
        return vec![first];
    };
    let mut out: Vec<String> = Vec::new();
    let mut words = script
        .split(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')'))
        .filter(|w| !w.is_empty());
    while let Some(w) = words.next() {
        if w == "exec" {
            if let Some(b) = words.next().and_then(base) {
                if !b.starts_with('-') && !b.starts_with('$') && !out.contains(&b) {
                    out.push(b);
                }
            }
        }
    }
    if out.is_empty() {
        out.push(first);
    }
    out
}

/// Mask `units` for the user manager (`$XDG_RUNTIME_DIR/systemd/user/<unit>` -> `/dev/null`).
/// Returns how many were masked.
fn mask_units(runtime: &std::path::Path, units: &[String]) -> usize {
    let dest = runtime.join("systemd/user");
    if fs::create_dir_all(&dest).is_err() {
        return 0;
    }
    units
        .iter()
        .filter(|u| {
            let at = dest.join(u);
            let _ = fs::remove_file(&at);
            std::os::unix::fs::symlink("/dev/null", &at).is_ok()
        })
        .count()
}

/// Exports the one session the login1 stand-in serves, as `pam_systemd` does for a login: its id, its
/// seat and its class. Every child inherits them, the user manager and the units it starts among them;
/// units such as LocalSearch's are conditioned on `XDG_SESSION_CLASS=user` (#339).
fn export_login_session() {
    std::env::set_var("XDG_SESSION_ID", crate::login1::SESSION_ID);
    std::env::set_var("XDG_SEAT", crate::login1::SEAT);
    std::env::set_var("XDG_SESSION_CLASS", crate::login1::SESSION_CLASS);
}

/// Start the user manager with the shim preloaded; its units start the bus and the session. The
/// host display stays out of its environment, like the buses (see `start_dbus`).
fn start_systemd_user(
    bin: &std::path::Path,
    shim: &std::path::Path,
    dir: &std::path::Path,
) -> Result<Child> {
    let preload = prepend_preload(shim, std::env::var("LD_PRELOAD").ok().as_deref());
    let mut cmd = Command::new(bin);
    // The argument keeps the manager's own messages in the same journal as unit output.
    cmd.args(["--user", "--log-target=journal"]);
    // `DROIDC_SYSTEMD_STDIO=inherit` sends unit output to our stdout instead of the journal
    // (CI logs, debugging).
    if std::env::var("DROIDC_SYSTEMD_STDIO").as_deref() == Ok("inherit") {
        cmd.args([
            "--default-standard-output=inherit",
            "--default-standard-error=inherit",
        ]);
    }
    if let Ok(level) = std::env::var("DROIDC_SYSTEMD_LOG_LEVEL") {
        // The manager ignores SYSTEMD_LOG_LEVEL for its own messages; only the argument counts.
        cmd.arg(format!("--log-level={level}"));
    }
    // Under CGSHIM_TRACE every process the manager starts writes the dynamic loader's trace to
    // /tmp/lddebug.<pid>, to see which one cannot preload the shim and why (the services inherit these).
    if std::env::var_os("CGSHIM_TRACE").is_some() {
        cmd.env("LD_DEBUG", "files,libs")
            .env("LD_DEBUG_OUTPUT", "/tmp/lddebug");
    }
    cmd.env("LD_PRELOAD", preload)
        .env("XDG_RUNTIME_DIR", dir)
        .env("SYSTEMD_LOG_TARGET", "journal")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY")
        .env_remove("XAUTHORITY")
        .stdin(Stdio::null())
        .spawn()
        .context(bin.display())
}

/// Whether `pid` has the shim mapped. On the API 34 emulator a `systemd --user` started right after another
/// session ended sometimes comes up without it ("ld.so: ... cannot be preloaded"; its trace never gets a
/// link map for the shim), and then fails with no bus. `None` when the process's mappings cannot be read.
fn shim_mapped(pid: u32) -> Option<bool> {
    fs::read_to_string(format!("/proc/{pid}/maps"))
        .ok()
        .map(|m| m.contains("cgshim"))
}

/// [`start_systemd_user`], checked: if the manager has not mapped the shim within a few seconds (or exited),
/// kill it and start again, up to `attempts` times; the last start is returned unchecked. Skipped when the
/// shim file does not exist or mappings cannot be read, where the check could only misfire.
fn start_systemd_user_with_shim(
    bin: &std::path::Path,
    shim: &std::path::Path,
    dir: &std::path::Path,
    attempts: u32,
) -> Result<Child> {
    if !shim.is_file() {
        return start_systemd_user(bin, shim, dir);
    }
    eprintln!(
        "note: starting systemd --user with {} (up to {attempts} tries)",
        shim.display()
    );
    for attempt in 1..attempts {
        // Preload a plain copy in the runtime dir rather than the bind-mounted file: from the second
        // session of an app run on, the loader failed to open the bind-mounted path for the manager's
        // children ("cannot be preloaded"), and the copy is a file like any other.
        let copy = dir.join("cgshim.so");
        let using = if fs::copy(shim, &copy).is_ok() {
            copy.as_path()
        } else {
            shim
        };
        let mut child = start_systemd_user(bin, using, dir)?;
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut readable = false;
        loop {
            match shim_mapped(child.id()) {
                Some(true) => {
                    eprintln!(
                        "note: systemd --user (pid {}) has the shim mapped (attempt {attempt})",
                        child.id()
                    );
                    return Ok(child);
                }
                Some(false) => readable = true,
                None => {}
            }
            if matches!(child.try_wait(), Ok(Some(_))) || std::time::Instant::now() > deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if !readable {
            // cannot tell: do not kill a manager that may be fine
            eprintln!(
                "note: cannot read /proc/{}/maps; not checking for the shim",
                child.id()
            );
            return Ok(child);
        }
        eprintln!("warn: systemd --user did not load the shim (attempt {attempt}/{attempts}); starting it again");
        let _ = child.kill();
        let _ = child.wait();
        std::thread::sleep(Duration::from_millis(500));
    }
    start_systemd_user(bin, shim, dir)
}

/// Wait until something accepts connections on `socket`.
fn wait_for_socket(socket: &std::path::Path, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if UnixStream::connect(socket).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

#[derive(Debug)]
pub struct SessionOpts {
    /// droidc root and container (inside the guest `DROIDC_ROOT`, i.e. `/run/droidc/root`, and
    /// `DROIDC_CONTAINER`).
    pub root: crate::layout::Root,
    /// The session to start (`droidc session list`); `None`: the default.
    pub id: Option<String>,
    pub params: session::Params,
}

pub const SYSTEM_BUS_SOCKET: &str = "/run/dbus/system_bus_socket";

/// Services provided by the guest runtime for `droidc apps` preflight. Add a name here only when
/// its stand-in is started by the runtime and supports the corresponding application.
pub(crate) const APP_SERVICE_CAPABILITIES: &[&str] = &[];

/// A system bus for the session. Nothing system-wide runs on it, so most names are unknown, but
/// clients that need a connection get one: gnome-shell 50 aborts at startup without it.
fn start_system_bus() -> Option<Child> {
    start_bus(
        std::path::Path::new(SYSTEM_BUS_SOCKET),
        "system",
        "DBUS_SYSTEM_BUS_ADDRESS",
    )
}

/// Orphaned descendants (double-forked daemons) are re-parented to the nearest subreaper, else to
/// the host's init, where we would never reap them or see them exit. Best effort.
pub(crate) fn become_subreaper() {
    if let Err(e) = rustix::process::set_child_subreaper(Some(rustix::process::getpid())) {
        eprintln!("warn: could not become a child subreaper: {e}");
    }
}

/// A stand-in on the system bus: `droidc <name>` (this binary; `env`, if set, replaces it in tests).
/// `login1` stands in for logind, `polkit` for polkitd; each leaves a real one in charge if it owns
/// the name.
fn start_standin(name: &str, env: &str) -> Option<Child> {
    let argv = match std::env::var(env) {
        Ok(b) => vec![b],
        Err(_) => vec![
            std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "droidc".into()),
            name.into(),
        ],
    };
    match spawn(&argv, &[]) {
        Ok(c) => Some(c),
        Err(e) => {
            eprintln!("warn: {name}: {e}");
            None
        }
    }
}

/// The system bus (unless one is given) and the logind, polkit and hostnamed/timedated/localed
/// stand-ins on it.
fn start_system_services() -> Vec<Child> {
    let mut out = Vec::new();
    if std::env::var_os("DBUS_SYSTEM_BUS_ADDRESS").is_none() {
        out.extend(start_system_bus());
    }
    // They answer on that bus; without one (neither dbus-daemon nor dbus-broker started) there is
    // nothing to serve.
    if std::env::var_os("DBUS_SYSTEM_BUS_ADDRESS").is_some() {
        out.extend(start_standin("login1", "DROIDC_LOGIN1"));
        out.extend(start_standin("polkit", "DROIDC_POLKIT"));
        out.extend(start_standin("system-settings", "DROIDC_SYSTEM_SETTINGS"));
    }
    out
}

/// A container's user services, run by `droidc user-services` (see `usersvc.rs`): the session bus, or the
/// image's `systemd --user` and the system bus and logind stand-in its units expect.
#[derive(Debug)]
pub(crate) struct UserServices {
    children: Vec<Child>,
    journal: Option<(u32, PathBuf)>,
    journal_forwarder: Option<u32>,
    /// Index in `children` of the bus's owner (`dbus-daemon` or `systemd --user`), started again if it goes.
    owner: Option<usize>,
    shim: Option<PathBuf>,
    pub systemd: bool,
    pub bus: String,
    pub system_bus: Option<String>,
    /// The early document store (see [`UserServices::serve_documents`]); dropping it gives the name up.
    documents: Option<zbus::blocking::Connection>,
    /// Whether [`UserServices::retry_documents`] should try once more: serving failed after a restart.
    documents_retry: bool,
}

impl UserServices {
    /// Forget a child that was reaped (so `stop` cannot hit a reused pid). True if it owned the bus.
    pub fn reaped(&mut self, pid: u32) -> bool {
        let Some(i) = self.children.iter().position(|c| c.id() == pid) else {
            return false;
        };
        // Already reaped by the keeper's wait; nothing left to wait for.
        #[allow(clippy::zombie_processes)]
        drop(self.children.remove(i));
        let owner_reaped = match self.owner {
            Some(o) if o == i => {
                self.owner = None;
                true
            }
            Some(o) if o > i => {
                self.owner = Some(o - 1);
                false
            }
            _ => false,
        };
        if self.journal_forwarder == Some(pid) {
            self.journal_forwarder = None;
        }
        if self.journal.as_ref().is_some_and(|(id, _)| *id == pid) {
            if let Some((_, runtime)) = self.journal.take() {
                if let Some(forwarder) = self.journal_forwarder.take() {
                    stop_all(&[forwarder], Duration::from_secs(1));
                    self.reaped(forwarder);
                }
                eprintln!(
                    "warn: journald exited; new unit logs use droidc log --read; \
                     restart active units to reconnect their output"
                );
                crate::journal::start_fallback(&runtime, true);
            }
        }
        owner_reaped
    }

    /// Start the bus's owner again, on the same socket.
    pub fn restart_owner(&mut self, dir: &std::path::Path) -> Result<()> {
        let bus = dir.join("bus");
        retire_stale_socket(&bus, Duration::from_secs(1));
        let child = match (&self.shim, self.systemd) {
            (Some(shim), true) => {
                clear_stale_manager_state(dir);
                let c = start_systemd_user_with_shim(std::path::Path::new(SYSTEMD), shim, dir, 4)?;
                if !wait_for_socket(&bus, Duration::from_secs(30)) {
                    eprintln!("warn: systemd --user did not open {} in 30s", bus.display());
                }
                c
            }
            _ => start_session_bus(dir)
                .ok_or_else(|| Error::internal("could not start the session bus"))?,
        };
        self.children.push(child);
        self.owner = Some(self.children.len() - 1);
        // The old connection went with the bus. A bus the user manager activates may take a while.
        self.documents_retry = !self.serve_documents(dir, BUS_ANSWER_TIMEOUT);
        Ok(())
    }

    /// Tries once more to serve the early document store when that failed after the bus restarted
    /// (see [`UserServices::restart_owner`]); the keeper calls it on each turn of its loop. Only one
    /// retry: after that the portal waits for host-link, as it did before #305's fix.
    pub fn retry_documents(&mut self, dir: &std::path::Path) {
        if std::mem::take(&mut self.documents_retry) {
            self.serve_documents(dir, Duration::from_secs(5));
        }
    }

    /// Answers for the document portal from the start where droidc's store stands in for it, so
    /// `xdg-desktop-portal` can start before host-link does (#305; see [`xdg_desktop_portal_droidc::documents::serve_early`]).
    /// Before the keeper says it is ready: no session can start ahead of it.
    ///
    /// Only once the bus answers (within `wait`): a socket `systemd --user` holds for a bus unit that
    /// failed accepts a connection and never replies, and connecting to it would hang the keeper.
    /// Returns false when the store is wanted and could not be served.
    pub fn serve_documents(&mut self, dir: &std::path::Path, wait: Duration) -> bool {
        self.documents = None;
        if !xdg_desktop_portal_droidc::documents::wanted() {
            return true;
        }
        if !bus_answers(&dir.join("bus"), wait) {
            eprintln!(
                "warn: documents: no bus answers on {}; the desktop portal can't start before \
                 host-link",
                dir.join("bus").display()
            );
            return false;
        }
        match xdg_desktop_portal_droidc::documents::serve_early(
            &crate::portal_host::files_dir(),
            dir,
        ) {
            Ok((conn, owner)) => {
                if owner {
                    eprintln!(
                        "note: documents: answering for the document portal until host-link does"
                    );
                }
                self.documents = Some(conn);
                true
            }
            Err(e) => {
                eprintln!("warn: documents: {e}; the desktop portal can't start before host-link");
                false
            }
        }
    }

    pub fn stop(&mut self) {
        let pids: Vec<u32> = self.children.iter().map(Child::id).collect();
        stop_all(&pids, Duration::from_secs(3));
        self.children.clear();
        self.owner = None;
        self.documents = None;
        self.documents_retry = false;
        self.journal = None;
        self.journal_forwarder = None;
    }
}

/// Starts a container's user services in the calling process (the keeper). With `spec` (the image's
/// graphical session), the user manager's units for the session's own services are masked up front.
pub(crate) fn start_user_services(
    dir: &std::path::Path,
    mode: SystemdMode,
    spec: Option<&SessionSpec>,
) -> Result<UserServices> {
    // The keeper may be its own process: give the buses and their activated services the
    // network-interface shim too (a no-op where its supervisor already did).
    preload_shims();
    offer_openxr(dir);
    if let Err(e) = ensure_machine_id(std::path::Path::new(MACHINE_ID)) {
        eprintln!("warn: could not initialise {MACHINE_ID}: {e}");
    }
    // What systemd-tmpfiles-setup would have made of the image's empty /var, before anything uses it.
    crate::boot::apply_tmpfiles();
    let shim = resolve_systemd(
        mode,
        std::path::Path::new(SYSTEMD),
        &std::env::var_os("DROIDC_CGSHIM")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_SHIM)),
    )?;
    // Before the buses start: activated services inherit the bus's environment.
    if spec.is_some() || shim.is_some() {
        export_login_session();
    }
    // Ours alone: an inherited address would be another bus, and the keeper is the bus's owner.
    std::env::remove_var("DBUS_SESSION_BUS_ADDRESS");
    let mut svc = UserServices {
        children: Vec::new(),
        journal: None,
        journal_forwarder: None,
        owner: None,
        shim: shim.clone(),
        systemd: false,
        bus: String::new(),
        system_bus: None,
        documents: None,
        documents_retry: false,
    };
    // Both buses can activate programs that log, even without a user manager.
    if let Some(child) = crate::journal::start_services(dir, true) {
        svc.journal = Some((child.id(), dir.to_path_buf()));
        svc.children.push(child);
        if let Some(forwarder) = crate::journal::start_forwarding() {
            svc.journal_forwarder = Some(forwarder.id());
            svc.children.push(forwarder);
        }
    }
    if shim.is_some() {
        // What the user manager's units expect on the system bus: a bus, and logind answering on it
        // (`systemd --user` itself logs "Failed to connect to system bus" without one).
        svc.children.extend(start_system_services());
        svc.system_bus = std::env::var("DBUS_SYSTEM_BUS_ADDRESS").ok();
    }
    // Once the system helper can be reached: Flathub and the image's other remotes.d, as a first boot
    // would add them. Reaped with the rest.
    svc.children.extend(crate::boot::start_flatpak_remotes());
    if let Some(shim) = &shim {
        explain_shim_access(shim);
        probe_preload(shim, "true", &[], 2);
        probe_preload(shim, SYSTEMD, &["--version"], 3);
        // An earlier keeper (or an older droidc's supervisor) may have left its bus and generated units.
        if !retire_stale_socket(&dir.join("bus"), Duration::from_secs(5)) {
            eprintln!(
                "warn: something still listens on {}",
                dir.join("bus").display()
            );
        }
        clear_stale_manager_state(dir);
        let started = prepare_systemd(
            std::path::Path::new("/run"),
            std::path::Path::new(CGROUP_ROOT),
        )
        .and_then(|fake| {
            configure_user_units(
                dir,
                fake,
                fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open("/dev/fuse")
                    .is_ok(),
            )?;
            if fake {
                // Before the manager starts: it consults the tree from its first unit on.
                let me = std::process::id() as i32;
                std::thread::spawn(move || {
                    crate::cgroups::Cgroups::new(
                        CGROUP_ROOT,
                        crate::cgroups::Scope::Descendants(me),
                    )
                    .run(Duration::from_millis(200))
                });
            }
            if let Err(why) = prefer_dbus_daemon(dir, std::path::Path::new(USER_UNITS)) {
                eprintln!("warn: the image's own bus unit is used ({why})");
            }
            if let Some(spec) = spec {
                mask_units(dir, &units_replaced_by_services(&spec.services));
            }
            if !write_graphical_target(dir) {
                eprintln!("warn: could not write {GRAPHICAL_TARGET}");
            }
            if let Err(e) = offer_portals(dir) {
                eprintln!("warn: portals: {e}; apps may wait for one that can't start");
            }
            start_systemd_user_with_shim(std::path::Path::new(SYSTEMD), shim, dir, 4)
        });
        match started {
            Ok(child) => {
                svc.children.push(child);
                svc.owner = Some(svc.children.len() - 1);
                svc.systemd = true;
                // The image's `dbus.socket` user unit listens here; real systemd activates the bus.
                let bus = dir.join("bus");
                if !wait_for_socket(&bus, Duration::from_secs(30)) {
                    eprintln!("warn: systemd --user did not open {} in 30s", bus.display());
                }
                if bus_answers(&bus, BUS_ANSWER_TIMEOUT) {
                    svc.bus = format!("unix:path={}", bus.display());
                    std::env::set_var("DBUS_SESSION_BUS_ADDRESS", &svc.bus);
                } else {
                    let why = format!(
                        "no bus answers on {} under systemd --user: the image's bus unit failed \
                         (see `systemctl --user status dbus.service`)",
                        bus.display()
                    );
                    if mode == SystemdMode::On {
                        svc.stop();
                        return Err(Error::internal(why));
                    }
                    if dbus_daemon_bin().is_none() && crate::broker::find().is_none() {
                        // Nothing to fall back to. Keep systemd --user and its socket, as before the
                        // check, so the session still starts (#194).
                        eprintln!(
                            "warn: {why}; the image has neither dbus-daemon nor dbus-broker to use \
                             instead, so the bus there may not answer"
                        );
                        svc.bus = format!("unix:path={}", bus.display());
                        std::env::set_var("DBUS_SESSION_BUS_ADDRESS", &svc.bus);
                        // systemd runs the timers; a host that sets alarms hears of them from this.
                        if let Some(c) = start_standin("user-timers", "DROIDC_USER_TIMERS") {
                            svc.children.push(c);
                        }
                        return Ok(svc);
                    }
                    eprintln!("warn: {why}; stopping systemd --user and starting a bus itself");
                    if let Some(o) = svc.owner.take() {
                        // stop_all reaps it.
                        #[allow(clippy::zombie_processes)]
                        let manager = svc.children.remove(o);
                        stop_all(&[manager.id()], Duration::from_secs(3));
                    }
                    svc.systemd = false;
                    retire_stale_socket(&bus, Duration::from_secs(1));
                }
            }
            Err(e) if mode == SystemdMode::On => {
                svc.stop();
                return Err(e);
            }
            Err(e) => eprintln!("warn: systemd --user not started, using dbus-daemon: {e}"),
        }
    }
    if !svc.systemd {
        // This bus starts the portals itself.
        crate::portal_start::withdraw(dir);
        if let Err(e) = offer_bundled_portal(dir) {
            eprintln!("warn: portals: {e}");
        }
        if let Some(c) = start_session_bus(dir) {
            svc.children.push(c);
            svc.owner = Some(svc.children.len() - 1);
            // Without dbus-daemon's guid: a bus started again after a crash has a new one, and the
            // address the supervisors hand out must still match it.
            std::env::set_var(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}", dir.join("bus").display()),
            );
        }
        // The image's user manager isn't running: rookery's runs the user's timers.
        if let Some(c) = start_standin("user-manager", "DROIDC_USER_MANAGER") {
            svc.children.push(c);
        }
        match std::env::var("DBUS_SESSION_BUS_ADDRESS") {
            Ok(a) => svc.bus = a,
            Err(_) => {
                svc.stop();
                return Err(Error::not_found(
                    "no session bus: none could be started (see the warnings above)",
                ));
            }
        }
    }
    Ok(svc)
}

pub fn supervise(cmd: &[String]) -> Result<i32> {
    supervise_with(cmd, &Opts::default())
}

pub fn supervise_with(cmd: &[String], opts: &Opts) -> Result<i32> {
    let entry = match &opts.session {
        Some(so) => Some(
            session::catalog(&so.root)?
                .choose(so.id.as_deref())?
                .clone(),
        ),
        None => None,
    };
    let mut spec = entry.as_ref().and_then(|e| e.spec.clone());
    if spec.is_none() && cmd.is_empty() {
        return Err(Error::invalid("supervise needs a command after --"));
    }
    if entry.as_ref().is_some_and(session::Entry::nested_phosh) {
        let so = opts.session.as_ref().expect("session entry");
        if let Err(e) = crate::phoc::set_scale(&so.root, so.params.scale) {
            eprintln!("warn: could not configure nested Phosh output: {e}");
        }
        // A phoc the session starts itself reads `phoc.ini` from its working directory, not the
        // file bound over `/etc/phosh/phoc.ini`: name ours.
        if let Some(s) = spec.as_mut() {
            let config = crate::phoc::path(&so.root);
            if let Some(argv) = crate::phoc::with_config(&s.exec, &config) {
                s.exec = argv;
            }
        }
    }
    if spec
        .as_ref()
        .is_some_and(|s| s.renderer == Renderer::Screencast)
        && cmd.is_empty()
        && std::env::var_os("DROIDC_BRIDGE").is_none()
    {
        crate::bridge::check_capture_tools()?;
    }
    become_subreaper();
    let dir = runtime_dir()?;
    std::env::set_var("XDG_RUNTIME_DIR", &dir);
    // Flatpak apps in the app grid and for `gtk-launch`: nothing else here runs `flatpak.sh` (#294).
    crate::data_dirs::export_flatpak_exports();
    // Links from terminals (sign-in flows, `xdg-open` outside the desktop) go to Android.
    let shim = std::path::Path::new(crate::open::SHIM).exists();
    if let Some(b) = crate::open::browser(std::env::var_os("BROWSER").as_deref(), shim) {
        std::env::set_var("BROWSER", b);
    }
    // Before anything is started (and before any thread): every child inherits it, the
    // container's user services included when this supervisor is the one that starts them.
    preload_shims();
    offer_openxr(&dir);
    shared_tmp_dirs(&TMP_DIRS.map(std::path::Path::new));
    if let Some(e) = &entry {
        std::env::set_var("XDG_SESSION_TYPE", "wayland");
        if let Some(d) = e.current_desktop() {
            std::env::set_var("XDG_CURRENT_DESKTOP", d);
        }
        if let Some(d) = e.session_desktop() {
            std::env::set_var("XDG_SESSION_DESKTOP", d);
        }
    }
    // The container's bus (or user manager), shared with its other supervisors and kept by
    // `droidc user-services` rather than by us: a terminal's bus no longer dies with the desktop.
    // The command runs even without a bus, unless systemd was demanded.
    let lease = match crate::usersvc::attach(&dir, opts.systemd) {
        Ok(l) => l,
        Err(e) if opts.systemd == SystemdMode::On => return Err(e),
        Err(e) => {
            eprintln!("warn: no session bus: {e}");
            None
        }
    };
    let user_manager = lease.as_ref().is_some_and(|l| l.state.systemd);
    if spec.is_some() || user_manager {
        // The one session/seat the login1 stand-in serves; mutter and libsystemd look them up by id.
        export_login_session();
    }
    // Long-running helpers (session services), stopped when the session ends.
    let mut background: Vec<Child> = Vec::new();
    // The session's own services, watched: an exit is logged, an early one restarted (#66).
    let services = Services::new();
    let record = SessionRecord::new(&dir);
    if spec.is_some() {
        // Before the compositor picks its display: a dead session's leftovers would push it to the next.
        crate::displays::sweep_and_report(&dir);
        crate::displays::make_socket_dirs(&crate::displays::x_tmp());
    }
    // The first of these to exit ends the supervisor; the first one's status wins ties.
    let critical = match (&entry, &spec, &opts.session) {
        (Some(entry), Some(spec), Some(so)) => start_session(
            entry,
            spec,
            &so.params,
            &dir,
            cmd,
            user_manager,
            &record,
            &mut background,
            &services,
        )?,
        _ => {
            // A terminal opened while the desktop runs: GUI programs started from it open there (#169).
            let from_session = crate::session_env::for_command(
                |k| std::env::var_os(k),
                &dir,
                &crate::displays::x_tmp(),
            );
            if !from_session.is_empty() {
                let names: Vec<&str> = from_session.iter().map(|(k, _)| k.as_str()).collect();
                eprintln!("note: from the running desktop: {}", names.join(", "));
            }
            let env: Vec<(&str, Option<&str>)> = from_session
                .iter()
                .map(|(k, v)| (k.as_str(), Some(v.as_str())))
                .collect();
            portals_see_the_display(&dir);
            vec![spawn(cmd, &env)?]
        }
    };
    let code = wait_for_any(&critical, &services)?;
    let mut all: Vec<u32> = critical.iter().map(Child::id).collect();
    all.extend(background.iter().map(Child::id));
    all.extend(services.close());
    stop_all(&all, Duration::from_secs(3));
    if spec.is_some() {
        record.end();
        if let Some(s) = &spec {
            deactivate_graphical_session(GraphicalTarget::of(user_manager, &s.exec));
        }
        crate::displays::sweep_and_report(&dir);
    }
    drop(lease);
    Ok(code)
}

/// Spawns `argv` with `env` changes (`None` removes the variable).
fn spawn(argv: &[String], env: &[(&str, Option<&str>)]) -> Result<Child> {
    let mut c = Command::new(&argv[0]);
    c.args(&argv[1..]);
    for (k, v) in env {
        match v {
            Some(v) => c.env(k, v),
            None => c.env_remove(k),
        };
    }
    c.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Error::not_found(format!("{}: command not found", argv[0]))
        } else {
            Error::internal(format!("{}: {e}", argv[0]))
        }
    })
}

/// Starts the graphical session described by `spec`; returns the critical children, the one whose
/// exit status the supervisor reports first.
#[allow(clippy::too_many_arguments)]
fn start_session(
    entry: &session::Entry,
    spec: &SessionSpec,
    params: &session::Params,
    dir: &std::path::Path,
    cmd: &[String],
    user_manager: bool,
    record: &SessionRecord,
    background: &mut Vec<Child>,
    services: &std::sync::Arc<Services>,
) -> Result<Vec<Child>> {
    // The host compositor (Selkie) listens on $XDG_RUNTIME_DIR/<display>.
    let host_display = std::env::var("WAYLAND_DISPLAY")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| params.wayland_display.clone());
    if !dir.join(&host_display).exists() {
        eprintln!(
            "warn: no host compositor socket at {}",
            dir.join(&host_display).display()
        );
    }
    let params = session::Params {
        wayland_display: host_display.clone(),
        ..params.clone()
    };
    // With the user manager running the buses are already up. The session's own services are still
    // started here: the image's units for them are masked (see `units_replaced_by_services`).
    if !user_manager {
        background.extend(start_system_services());
    }
    let host = [("WAYLAND_DISPLAY", Some(host_display.as_str()))];
    // In order, each PipeWire waited for before what follows it connects (#66).
    for svc in session_services(&spec.services, pipewire_pulse()) {
        let argv = session::fill(&svc, &params);
        let env = vec![("WAYLAND_DISPLAY".to_string(), Some(host_display.clone()))];
        match services.start(service_name(&svc), argv, env) {
            Ok(_) => {
                if service_programs(&svc).iter().any(|p| p == "pipewire") {
                    let sock = dir.join(pipewire_socket_name());
                    if !wait_for_socket(&sock, PIPEWIRE_WAIT) {
                        eprintln!(
                            "warn: PipeWire did not answer on {} within {}s",
                            sock.display(),
                            PIPEWIRE_WAIT.as_secs()
                        );
                    }
                }
            }
            Err(e) => eprintln!("warn: session service {}: {e}", svc[0]),
        }
    }
    let exec = session::fill(&spec.exec, &params);
    if crate::soft_render::is_gnome_shell(&exec) {
        // Before the shell reads its extension list: blur on llvmpipe pins several cores (#67).
        crate::soft_render::apply(|k| std::env::var(k).ok());
    }
    let gnome = crate::soft_render::is_gnome_shell(&exec);
    if gnome {
        // Before the shell, which (with Mutter) calls it as it starts (#68).
        start_session_manager(services);
    }
    // GNOME's settings daemons, once the shell's display is up (#68).
    let gsd = gnome.then(|| std::sync::Arc::clone(services));
    let target = GraphicalTarget::of(user_manager, &exec);
    announce_session_display(dir, &host_display, target, record, gsd);
    Ok(match spec.renderer {
        Renderer::Wayland => {
            let mut env = entry.compositor_env(std::env::var_os("WLR_BACKENDS").is_some());
            env.extend_from_slice(&host);
            let session = spawn(&exec, &env)?;
            if cmd.is_empty() {
                vec![session]
            } else {
                vec![spawn(cmd, &host)?, session]
            }
        }
        Renderer::Screencast => {
            // Headless: the session compositor must not try to nest in the host compositor.
            let session = spawn(&exec, &[("WAYLAND_DISPLAY", None)])?;
            let bridge = if cmd.is_empty() {
                // `droidc bridge` (this binary); DROIDC_BRIDGE replaces it in tests.
                let mut argv = match std::env::var("DROIDC_BRIDGE") {
                    Ok(b) => vec![b],
                    Err(_) => vec![
                        std::env::current_exe()
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|_| "droidc".into()),
                        "bridge".into(),
                    ],
                };
                argv.extend([
                    "--width".into(),
                    params.width.to_string(),
                    "--height".into(),
                    params.height.to_string(),
                    "--scale".into(),
                    params.scale.to_string(),
                ]);
                argv
            } else {
                cmd.to_vec()
            };
            vec![spawn(&bridge, &host)?, session]
        }
    })
}

/// This session's display variables in `$XDG_RUNTIME_DIR` for the container's terminals (see
/// [`crate::session_env`]). Written from the background until [`SessionRecord::end`], then removed.
struct SessionRecord {
    runtime: PathBuf,
    /// Set once the session ended: nothing is written after that.
    ended: std::sync::Arc<std::sync::Mutex<bool>>,
}

impl SessionRecord {
    fn new(runtime: &std::path::Path) -> Self {
        SessionRecord {
            runtime: runtime.to_path_buf(),
            ended: Default::default(),
        }
    }

    /// Holding the returned guard keeps shutdown after an in-flight display announcement.
    fn active(ended: &std::sync::Mutex<bool>) -> Option<std::sync::MutexGuard<'_, bool>> {
        let ended = ended.lock().unwrap_or_else(|e| e.into_inner());
        if *ended {
            None
        } else {
            Some(ended)
        }
    }

    /// Writes `vars` as this session's, unless it has ended.
    fn write(runtime: &std::path::Path, ended: &std::sync::Mutex<bool>, vars: &[(&str, String)]) {
        let Some(_active) = SessionRecord::active(ended) else {
            return;
        };
        if let Err(e) = crate::session_env::write(runtime, std::process::id(), vars) {
            eprintln!("warn: {}: {e}", crate::session_env::path(runtime).display());
        }
    }

    /// The session is over: removes its record, and nothing is written again.
    fn end(&self) {
        let mut ended = self.ended.lock().unwrap_or_else(|e| e.into_inner());
        *ended = true;
        crate::session_env::remove_if_ours(&self.runtime, std::process::id());
    }
}

/// Who brings the user manager's `graphical-session.target` up.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum GraphicalTarget {
    /// There is no user manager.
    None,
    /// The session's own command ([`runs_gnome_session`]).
    Session,
    /// droidc, with [`GRAPHICAL_TARGET`].
    Droidc,
}

impl GraphicalTarget {
    fn of(user_manager: bool, exec: &[String]) -> Self {
        match (user_manager, runs_gnome_session(exec)) {
            (false, _) => GraphicalTarget::None,
            (true, true) => GraphicalTarget::Session,
            (true, false) => GraphicalTarget::Droidc,
        }
    }
}

/// How long after the session's Wayland socket an X server for it is still looked for.
const X_WAIT: Duration = Duration::from_secs(60);

/// How long the session's X server gets to take its first client. GNOME Shell lets it once its own
/// interface is up, which takes a while on a slow device.
const X_ANSWER: Duration = Duration::from_secs(120);

/// What Mutter puts in the session's environment for X11.
const X_VARS: [&str; 3] = ["DISPLAY", "XAUTHORITY", "GNOME_SETUP_DISPLAY"];

/// Waits (in the background) for the session compositor's own Wayland socket and passes it to the
/// session bus's activation environment, so D-Bus-activated apps open in the session rather than on
/// the host compositor. Best effort; gives up after a minute.
fn announce_session_display(
    dir: &std::path::Path,
    host_display: &str,
    target: GraphicalTarget,
    record: &SessionRecord,
    gsd: Option<std::sync::Arc<Services>>,
) {
    let dir = dir.to_path_buf();
    let host = host_display.to_string();
    let existing: Vec<String> = wayland_sockets(&dir);
    // What answers before the compositor starts isn't the session's.
    let x_tmp = crate::displays::x_tmp();
    let x_before = crate::session_env::live_x_displays(&x_tmp);
    let auth_before = crate::session_env::mutter_auth_files(&dir);
    let ended = std::sync::Arc::clone(&record.ended);
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while std::time::Instant::now() < deadline {
            if *ended.lock().unwrap_or_else(|e| e.into_inner()) {
                return;
            }
            if let Some(name) = wayland_sockets(&dir)
                .into_iter()
                .find(|n| *n != host && !existing.contains(n))
            {
                let mut vars: Vec<(&str, String)> = vec![("WAYLAND_DISPLAY", name.clone())];
                for k in [
                    "XDG_CURRENT_DESKTOP",
                    "XDG_SESSION_DESKTOP",
                    "XDG_SESSION_TYPE",
                ] {
                    if let Ok(v) = std::env::var(k) {
                        vars.push((k, v));
                    }
                }
                // For terminals: the session's display, then its X server once it takes clients. Kept off
                // the bus's thread, so a stalled bus doesn't keep terminals from it.
                let (rdir, rended, x_tmp) =
                    (dir.clone(), std::sync::Arc::clone(&ended), x_tmp.clone());
                let (x_before, auth_before) = (x_before.clone(), auth_before.clone());
                let mut rvars = vars.clone();
                let xgsd = gsd.clone();
                std::thread::spawn(move || {
                    SessionRecord::write(&rdir, &rended, &rvars);
                    let x_deadline = std::time::Instant::now() + X_WAIT;
                    while std::time::Instant::now() < x_deadline {
                        if let Some(d) = crate::session_env::new_x_display(&x_tmp, &x_before) {
                            if !x_takes_clients(&d, &x_tmp, &rended) {
                                return;
                            }
                            rvars.push(("DISPLAY", d));
                            if let Some(a) = crate::session_env::new_auth_file(&rdir, &auth_before)
                            {
                                rvars.push(("XAUTHORITY", a.display().to_string()));
                            }
                            SessionRecord::write(&rdir, &rended, &rvars);
                            if let Some(s) = &xgsd {
                                start_gsd(s, true, &rvars);
                            }
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(500));
                    }
                });
                // The bus belongs to the container, not to this session: tell it what a session-started
                // bus would have inherited (xdg-desktop-portal picks its backend by the desktop's name).
                // Authentication can block on a broken bus; never hold up session teardown for it.
                let connection = zbus::blocking::Connection::session();
                // Serialize with end(): shutdown must clear the environment after this announcement,
                // never before it. Keep the guard through graphical target activation.
                let Some(_active) = SessionRecord::active(&ended) else {
                    return;
                };
                let gsd_vars = vars.clone();
                let env: std::collections::HashMap<&str, String> = vars.into_iter().collect();
                let r = connection.and_then(|c| {
                    let r = c.call_method(
                        Some("org.freedesktop.DBus"),
                        "/org/freedesktop/DBus",
                        Some("org.freedesktop.DBus"),
                        "UpdateActivationEnvironment",
                        &(env,),
                    );
                    if target != GraphicalTarget::None {
                        activate_graphical_session(&c, &dir, name.as_str(), target);
                    }
                    r
                });
                if let Err(e) = r {
                    eprintln!("warn: activation environment: {e}");
                }
                if let Some(s) = &gsd {
                    start_gsd(s, false, &gsd_vars);
                }
                drop(_active);
                // The image activates its own AT-SPI services. Don't hold session teardown up
                // while an optional service or bus answers. A new desktop starts with the screen
                // reader flags off; the host link turns them on again if Android's is running.
                crate::accessibility::start(&dir, false);
                return;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    });
}

/// Waits for the session's X server on `display` to take a client. False when the session ends first, and
/// when it hasn't for [`X_ANSWER`] (seconds in `DROIDC_X11_WAIT` replace it in tests): then its display is
/// also taken back ([`withdraw_x_display`]).
fn x_takes_clients(display: &str, x_tmp: &std::path::Path, ended: &std::sync::Mutex<bool>) -> bool {
    let limit = std::env::var("DROIDC_X11_WAIT")
        .ok()
        .and_then(|s| s.parse().ok())
        .map_or(X_ANSWER, Duration::from_secs);
    let Some(socket) = crate::session_env::x_socket(display, x_tmp) else {
        return false;
    };
    let started = std::time::Instant::now();
    loop {
        let left = limit.saturating_sub(started.elapsed());
        if crate::displays::x_answers(&socket, left) {
            return true;
        }
        // It hung up: the session is ending, or the compositor starts another.
        if SessionRecord::active(ended).is_none() {
            return false;
        }
        if started.elapsed() >= limit {
            withdraw_x_display(display, ended);
            return false;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// The session's X server takes no clients, so one that finds `display` in its environment would wait on
/// it for ever (#342). Takes X11 out of what the bus and the user manager start programs with: they use
/// Wayland instead, or say at once that there is no display. Terminals are never told of it.
///
/// The compositor has it in its own environment, and so do the programs it starts itself.
fn withdraw_x_display(display: &str, ended: &std::sync::Mutex<bool>) {
    eprintln!(
        "warn: the session's X server ({display}) takes no clients: X11 programs won't run in it. The \
         compositor's messages above may say why"
    );
    let connection = zbus::blocking::Connection::session();
    // Never after the session's end, when the next one's display may be there.
    let Some(_active) = SessionRecord::active(ended) else {
        return;
    };
    let r = connection.and_then(|c| {
        // The bus can't unset a variable; an empty DISPLAY is none.
        let empty: std::collections::HashMap<&str, &str> = X_VARS.map(|k| (k, "")).into();
        c.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "UpdateActivationEnvironment",
            &(empty,),
        )?;
        let manager = "org.freedesktop.systemd1";
        if zbus::blocking::fdo::DBusProxy::new(&c)?.name_has_owner(manager.try_into()?)? {
            c.call_method(
                Some(manager),
                "/org/freedesktop/systemd1",
                Some("org.freedesktop.systemd1.Manager"),
                "UnsetEnvironment",
                &(X_VARS.to_vec(),),
            )?;
        }
        Ok(())
    });
    if let Err(e) = r {
        eprintln!("warn: taking {display} out of the environment: {e}");
    }
}

/// `droidc session-manager` (this binary; DROIDC_SESSION_MANAGER replaces it in tests), watched like the
/// session's services, its [`crate::session_manager::LOGGED_OUT`] exit ending the session.
fn start_session_manager(services: &Services) {
    let argv = match std::env::var("DROIDC_SESSION_MANAGER") {
        Ok(b) if !b.is_empty() => vec![b],
        _ => vec![
            std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "droidc".into()),
            "session-manager".into(),
        ],
    };
    match services.start("session-manager".into(), argv, Vec::new()) {
        Ok(_) => services.last_ends_session(),
        Err(e) => eprintln!("warn: session-manager: {e}"),
    }
}

/// Starts the image's gnome-settings-daemon plugins ([`crate::gsd`]): those that need X (`x11`) once
/// the session's X display answers, the others once its Wayland display does. `vars` is the session's
/// environment (display, desktop). A daemon whose bus name already has an owner is left alone.
fn start_gsd(services: &Services, x11: bool, vars: &[(&str, String)]) {
    let finder = crate::gsd::Finder::from_env();
    let env: Vec<(String, Option<String>)> = vars
        .iter()
        .map(|(k, v)| (k.to_string(), Some(v.clone())))
        .collect();
    let mut started = Vec::new();
    for d in crate::gsd::DAEMONS.iter().filter(|d| d.x11 == x11) {
        let Some(argv) = finder.argv(d) else { continue };
        if crate::gsd::owned(&d.bus_name()) {
            continue;
        }
        match services.start(format!("gsd-{}", d.plugin), argv, env.clone()) {
            Ok(true) => started.push(d.plugin),
            Ok(false) => return,
            Err(e) => eprintln!("warn: gsd-{}: {e}", d.plugin),
        }
    }
    if !started.is_empty() {
        eprintln!(
            "note: started gnome-settings-daemon: {}",
            started.join(", ")
        );
    }
}

/// Tells the user manager which display the session has (units it activates, the portal among them, are
/// started with the manager's environment, not the bus's) and starts the graphical session target, unless
/// the session does that itself.
fn activate_graphical_session(
    c: &zbus::blocking::Connection,
    runtime: &std::path::Path,
    display: &str,
    target: GraphicalTarget,
) {
    let mut env = vec![
        format!("WAYLAND_DISPLAY={display}"),
        "XDG_SESSION_TYPE=wayland".to_string(),
    ];
    for k in ["XDG_CURRENT_DESKTOP", "XDG_SESSION_DESKTOP"] {
        if let Ok(v) = std::env::var(k) {
            env.push(format!("{k}={v}"));
        }
    }
    let r = (|| {
        let manager = |method: &str| {
            (
                Some("org.freedesktop.systemd1"),
                "/org/freedesktop/systemd1",
                Some("org.freedesktop.systemd1.Manager"),
                method.to_string(),
            )
        };
        let (dest, path, iface, m) = manager("SetEnvironment");
        c.call_method(dest, path, iface, m.as_str(), &(env,))?;
        // A backend may have failed in the preceding session. Reset only these units, never other
        // failures: the next D-Bus activation can retry with the new session's environment.
        for unit in PORTAL_BACKENDS {
            let (dest, path, iface, m) = manager("ResetFailedUnit");
            if let Err(e) = c.call_method(dest, path, iface, m.as_str(), &(unit,)) {
                eprintln!("warn: resetting {unit}: {e}");
            }
        }
        crate::portal_start::end_outside_session(c, runtime);
        // The image's own portal, should it have started before this session, has no display and chose
        // its backends for no desktop. One that is not running stays that way.
        let (dest, path, iface, m) = manager("TryRestartUnit");
        if let Err(e) = c.call_method(dest, path, iface, m.as_str(), &(PORTAL_FRONTEND, "replace"))
        {
            eprintln!("warn: restarting {PORTAL_FRONTEND} for the session: {e}");
        }
        if target == GraphicalTarget::Session {
            return Ok(());
        }
        let (dest, path, iface, m) = manager("StartUnit");
        c.call_method(
            dest,
            path,
            iface,
            m.as_str(),
            &(GRAPHICAL_TARGET, "replace"),
        )
        .map(|_| ())
    })();
    match r {
        Ok(()) if target == GraphicalTarget::Session => {
            eprintln!("note: the session starts graphical-session.target itself, with WAYLAND_DISPLAY={display}")
        }
        Ok(()) => eprintln!("note: started {GRAPHICAL_TARGET} with WAYLAND_DISPLAY={display}"),
        Err(e) => eprintln!("warn: starting {GRAPHICAL_TARGET}: {e}"),
    }
}

/// The session is over but the user manager stays (terminals still use it): stop the units the session
/// started and drop its display from the manager's environment. Best effort.
fn deactivate_graphical_session(target: GraphicalTarget) {
    if target == GraphicalTarget::None {
        return;
    }
    const DEST: Option<&str> = Some("org.freedesktop.systemd1");
    const PATH: &str = "/org/freedesktop/systemd1";
    const IFACE: Option<&str> = Some("org.freedesktop.systemd1.Manager");
    let r = zbus::blocking::Connection::session().and_then(|c| {
        if target == GraphicalTarget::Session {
            end_gnome_session(&c)?;
        } else {
            c.call_method(
                DEST,
                PATH,
                IFACE,
                "StopUnit",
                &(GRAPHICAL_TARGET, "replace"),
            )?;
        }
        c.call_method(
            DEST,
            PATH,
            IFACE,
            "UnsetEnvironment",
            &([&["WAYLAND_DISPLAY"], &X_VARS[..]].concat(),),
        )
        .map(|_| ())
    });
    if let Err(e) = r {
        eprintln!("warn: stopping {GRAPHICAL_TARGET}: {e}");
    }
}

/// The target gnome-session's own leader starts at logout: it conflicts with every target of the session.
const GNOME_SHUTDOWN: &str = "gnome-session-shutdown.target";

/// How long the session's units get to stop once their compositor is gone, before they are killed.
/// Phosh doesn't leave by itself then, and until it has, the next session finds this one half stopped
/// and ends at once; systemd would wait a minute and a half.
const GNOME_STOP_GRACE: Duration = Duration::from_secs(2);

/// How long the end of a session may hold up its supervisor in all.
const GNOME_STOP_LIMIT: Duration = Duration::from_secs(8);

/// Ends what gnome-session started in the user manager, and waits for it, so the next session starts
/// from nothing.
fn end_gnome_session(c: &zbus::blocking::Connection) -> zbus::Result<()> {
    type Job = (
        u32,
        String,
        String,
        String,
        zbus::zvariant::OwnedObjectPath,
        zbus::zvariant::OwnedObjectPath,
    );
    const DEST: Option<&str> = Some("org.freedesktop.systemd1");
    const PATH: &str = "/org/freedesktop/systemd1";
    const IFACE: Option<&str> = Some("org.freedesktop.systemd1.Manager");
    c.call_method(
        DEST,
        PATH,
        IFACE,
        "StartUnit",
        &(GNOME_SHUTDOWN, "replace-irreversibly"),
    )?;
    let start = std::time::Instant::now();
    // Since when each unit has been stopping; `None` once it was killed.
    let mut stopping: std::collections::HashMap<String, Option<std::time::Instant>> =
        Default::default();
    while start.elapsed() < GNOME_STOP_LIMIT {
        let jobs: Vec<Job> = c
            .call_method(DEST, PATH, IFACE, "ListJobs", &())?
            .body()
            .deserialize()?;
        if !jobs.iter().any(|(_, unit, ..)| unit == GNOME_SHUTDOWN) {
            return Ok(());
        }
        for (_, unit, kind, state, _, path) in &jobs {
            if kind != "stop" || state != "running" || !unit.ends_with(".service") {
                continue;
            }
            let since = stopping
                .entry(unit.clone())
                .or_insert_with(|| Some(std::time::Instant::now()));
            if since.is_none_or(|s| s.elapsed() < GNOME_STOP_GRACE) {
                continue;
            }
            *since = None;
            // Only the session's: a unit someone else is stopping keeps its own time.
            let part_of: Vec<String> = c
                .call_method(
                    DEST,
                    path.as_str(),
                    Some("org.freedesktop.DBus.Properties"),
                    "Get",
                    &("org.freedesktop.systemd1.Unit", "PartOf"),
                )
                .and_then(|m| m.body().deserialize::<zbus::zvariant::OwnedValue>())
                .ok()
                .and_then(|v| v.try_into().ok())
                .unwrap_or_default();
            if part_of_session(&part_of) {
                eprintln!("note: {unit} did not stop with its session, killing it");
                c.call_method(DEST, PATH, IFACE, "KillUnit", &(unit, "all", 9i32))?;
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    eprintln!(
        "warn: the session's units were still stopping after {}s",
        GNOME_STOP_LIMIT.as_secs()
    );
    Ok(())
}

/// Whether a unit's `PartOf=` ties it to a graphical session's targets.
fn part_of_session(part_of: &[String]) -> bool {
    part_of
        .iter()
        .any(|u| u.starts_with("gnome-session") || u.starts_with("graphical-session"))
}

/// Names of the Wayland sockets (`wayland-N`) in `dir`.
fn wayland_sockets(dir: &std::path::Path) -> Vec<String> {
    use std::os::unix::fs::FileTypeExt;
    fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_type().map(|t| t.is_socket()).unwrap_or(false))
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.starts_with("wayland-"))
                .collect()
        })
        .unwrap_or_default()
}

/// Reaps every child (including orphans re-parented to us) until one of `critical` exits;
/// returns its exit code (128 + signal when killed).
fn wait_for_any(critical: &[Child], services: &Services) -> Result<i32> {
    let pids: Vec<i32> = critical.iter().map(|c| c.id() as i32).collect();
    loop {
        match rustix::process::wait(rustix::process::WaitOptions::empty()) {
            Ok(Some((p, st))) => {
                let p = p.as_raw_nonzero().get();
                match services.reaped(p as u32, st.exit_status(), st.terminating_signal()) {
                    Reaped::Watched => continue,
                    Reaped::LoggedOut => {
                        eprintln!("droidc supervise: logged out");
                        return Ok(0);
                    }
                    Reaped::NotOurs => {}
                }
                if let Some(i) = pids.iter().position(|&c| c == p) {
                    if i > 0 {
                        eprintln!("droidc supervise: {} exited", critical_name(i));
                    }
                    return Ok(st
                        .exit_status()
                        .or_else(|| st.terminating_signal().map(|s| 128 + s))
                        .unwrap_or(1));
                }
            }
            Ok(None) => {}
            Err(e) if e == rustix::io::Errno::INTR => {}
            Err(e) => return Err(Error::internal(format!("wait: {e}"))),
        }
    }
}

/// A session service droidc started (`spec.services`), kept to report its exit and restart it.
struct Service {
    name: String,
    argv: Vec<String>,
    env: Vec<(String, Option<String>)>,
    child: Child,
    started: Instant,
    restarts: u32,
    /// The session manager stand-in, whose exit with [`crate::session_manager::LOGGED_OUT`] ends the
    /// session.
    ends_session: bool,
}

/// What a reaped pid was.
#[derive(Debug, PartialEq, Eq)]
enum Reaped {
    NotOurs,
    Watched,
    LoggedOut,
}

/// The session's services, shared with the threads that start some once the session is up (gsd,
/// #68). Each is spawned under the lock, so the supervisor, which reaps any child, always finds the
/// one that exited; once closed, nothing new starts.
#[derive(Default)]
struct Services {
    inner: std::sync::Mutex<(Vec<Service>, bool)>,
}

impl Services {
    fn new() -> std::sync::Arc<Services> {
        std::sync::Arc::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, (Vec<Service>, bool)> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Starts and watches `argv`. Ok(false) once the session is ending.
    fn start(
        &self,
        name: String,
        argv: Vec<String>,
        env: Vec<(String, Option<String>)>,
    ) -> Result<bool> {
        let mut g = self.lock();
        if g.1 {
            return Ok(false);
        }
        let child = spawn(&argv, &env_refs(&env))?;
        g.0.push(Service {
            name,
            argv,
            env,
            child,
            started: Instant::now(),
            restarts: 0,
            ends_session: false,
        });
        Ok(true)
    }

    /// Marks the service started last as the session manager ([`Service::ends_session`]).
    fn last_ends_session(&self) {
        if let Some(s) = self.lock().0.last_mut() {
            s.ends_session = true;
        }
    }

    /// Whether `pid` was one of these; if so its exit is logged (and an early one restarted).
    fn reaped(&self, pid: u32, code: Option<i32>, signal: Option<i32>) -> Reaped {
        let mut g = self.lock();
        let closed = g.1;
        match g.0.iter_mut().find(|s| s.child.id() == pid) {
            None => Reaped::NotOurs,
            Some(_) if closed => Reaped::Watched,
            Some(svc) if svc.ends_session && code == Some(crate::session_manager::LOGGED_OUT) => {
                Reaped::LoggedOut
            }
            Some(svc) => {
                svc.exited(code, signal);
                Reaped::Watched
            }
        }
    }

    /// Stops new starts and restarts; returns the pids to stop.
    fn close(&self) -> Vec<u32> {
        let mut g = self.lock();
        g.1 = true;
        g.0.iter().map(|s| s.child.id()).collect()
    }
}

fn env_refs(env: &[(String, Option<String>)]) -> Vec<(&str, Option<&str>)> {
    env.iter()
        .map(|(k, v)| (k.as_str(), v.as_deref()))
        .collect()
}

/// A service that exits this soon after it started is restarted: most often it lost a start-up race
/// (WirePlumber before PipeWire's socket, #66). One that ran longer stays stopped, and is logged.
const EARLY_EXIT: Duration = Duration::from_secs(5);
const MAX_RESTARTS: u32 = 3;
/// How long the services after PipeWire wait for its socket.
const PIPEWIRE_WAIT: Duration = Duration::from_secs(10);

impl Service {
    /// Called once its process was reaped: logs it and, after an early failure, starts it again after a
    /// short backoff (250 ms, then doubling).
    fn exited(&mut self, code: Option<i32>, signal: Option<i32>) {
        let ran = self.started.elapsed();
        let status = match (code, signal) {
            (Some(c), _) => format!("status {c}"),
            (None, Some(s)) => format!("signal {s}"),
            (None, None) => "unknown status".into(),
        };
        eprintln!(
            "droidc supervise: session service {} exited ({status}) after {:.1}s",
            self.name,
            ran.as_secs_f64()
        );
        // Exiting 0 is meant (another instance already serves, say), not a lost race.
        if code == Some(0) {
            return;
        }
        if ran >= EARLY_EXIT || self.restarts >= MAX_RESTARTS {
            if ran < EARLY_EXIT {
                eprintln!(
                    "warn: session service {}: gave up after {} restarts",
                    self.name, self.restarts
                );
            }
            return;
        }
        std::thread::sleep(Duration::from_millis(250 << self.restarts));
        self.restarts += 1;
        match spawn(&self.argv, &env_refs(&self.env)) {
            Ok(c) => {
                eprintln!(
                    "droidc supervise: restarted session service {} ({} of {MAX_RESTARTS})",
                    self.name, self.restarts
                );
                self.child = c;
                self.started = Instant::now();
            }
            Err(e) => eprintln!("warn: session service {}: {e}", self.name),
        }
    }
}

/// A service's name for the log: the programs it runs.
fn service_name(svc: &[String]) -> String {
    service_programs(svc).join("+")
}

/// The session's services as started: the spec's, plus `pipewire-pulse` after them when they run
/// PipeWire but not its PulseAudio server, which droidc masked with PipeWire's units
/// ([`units_replaced_by_services`]): without it, apps that speak the PulseAudio protocol (Firefox,
/// most Flatpak apps) have no server at all. Only when the image has it (`pulse`).
fn session_services(services: &[Vec<String>], pulse: Option<String>) -> Vec<Vec<String>> {
    let mut out = services.to_vec();
    let programs: Vec<String> = services.iter().flat_map(|s| service_programs(s)).collect();
    if programs.iter().any(|p| p == "pipewire") && !programs.iter().any(|p| p == "pipewire-pulse") {
        if let Some(p) = pulse {
            out.push(vec![p]);
        }
    }
    out
}

/// The image's `pipewire-pulse`, if it has one; DROIDC_PIPEWIRE_PULSE replaces it in tests.
fn pipewire_pulse() -> Option<String> {
    match std::env::var("DROIDC_PIPEWIRE_PULSE") {
        Ok(p) if !p.is_empty() => Some(p),
        _ => find_in_path("pipewire-pulse").map(|_| "pipewire-pulse".to_string()),
    }
}

/// PipeWire's core socket in `$XDG_RUNTIME_DIR`: `PIPEWIRE_CORE`, else `pipewire-0`.
fn pipewire_socket_name() -> String {
    std::env::var("PIPEWIRE_CORE")
        .ok()
        .filter(|v| !v.is_empty() && !v.contains('/'))
        .unwrap_or_else(|| "pipewire-0".into())
}

fn critical_name(i: usize) -> &'static str {
    if i == 1 {
        "the session compositor"
    } else {
        "a session process"
    }
}

/// TERM every pid, reap them for up to `grace`, then KILL what is left.
fn stop_all(pids: &[u32], grace: Duration) {
    use rustix::process::{kill_process, waitpid, Pid, Signal, WaitOptions};
    let mut left: Vec<Pid> = pids
        .iter()
        .filter_map(|&p| Pid::from_raw(p as i32))
        .collect();
    for p in &left {
        let _ = kill_process(*p, Signal::TERM);
    }
    let deadline = std::time::Instant::now() + grace;
    while !left.is_empty() && std::time::Instant::now() < deadline {
        left.retain(|p| matches!(waitpid(Some(*p), WaitOptions::NOHANG), Ok(None)));
        std::thread::sleep(Duration::from_millis(50));
    }
    for p in &left {
        let _ = kill_process(*p, Signal::KILL);
        let _ = waitpid(Some(*p), WaitOptions::empty());
    }
}

/// `wait` in [`wait_for_any`] reaps any child of the process, so tests that run a supervisor must not
/// overlap with tests that spawn and wait for their own children.
/// Reap every child (orphans included) until `pid` exits; its exit code, or 128+signal.
pub(crate) fn reap_until(pid: i32) -> Result<i32> {
    loop {
        match rustix::process::wait(rustix::process::WaitOptions::empty()) {
            Ok(Some((p, st))) if p.as_raw_nonzero().get() == pid => {
                return Ok(st
                    .exit_status()
                    .or_else(|| st.terminating_signal().map(|s| 128 + s))
                    .unwrap_or(1));
            }
            Ok(_) => {}
            Err(e) if e == rustix::io::Errno::INTR => {}
            Err(e) => return Err(Error::internal(format!("wait: {e}"))),
        }
    }
}

#[cfg(test)]
pub(crate) static CHILD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_openxr_manifest_names_the_runtime_library() {
        let m: serde_json::Value = serde_json::from_str(&openxr_manifest(std::path::Path::new(
            "/usr/lib/droidc/xrshim.so",
        )))
        .unwrap();
        assert_eq!(m["file_format_version"], "1.0.0");
        assert_eq!(m["runtime"]["library_path"], "/usr/lib/droidc/xrshim.so");
    }
    use std::os::unix::net::UnixListener;

    #[test]
    fn tmp_dirs_become_1777() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("tmp"), d.path().join("var-tmp"));
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        fs::set_permissions(&a, fs::Permissions::from_mode(0o722)).unwrap();
        fs::set_permissions(&b, fs::Permissions::from_mode(0o777)).unwrap();
        let missing = d.path().join("missing");
        shared_tmp_dirs(&[&a, &b, &missing]);
        for p in [&a, &b] {
            assert_eq!(
                fs::metadata(p).unwrap().permissions().mode() & 0o7777,
                0o1777
            );
        }
        assert!(!missing.exists());
    }

    #[test]
    fn preload_prepends_once() {
        let shim = std::path::Path::new("/usr/lib/droidc/ifshim.so");
        assert_eq!(prepend_preload(shim, None), "/usr/lib/droidc/ifshim.so");
        assert_eq!(prepend_preload(shim, Some("")), "/usr/lib/droidc/ifshim.so");
        assert_eq!(
            prepend_preload(shim, Some("/a.so")),
            "/usr/lib/droidc/ifshim.so:/a.so"
        );
        assert_eq!(
            prepend_preload(shim, Some("/a.so /usr/lib/droidc/ifshim.so")),
            "/a.so /usr/lib/droidc/ifshim.so"
        );
    }

    /// A minimal ELF64 header with one PT_LOAD and one PT_INTERP program header.
    fn elf_with_interp(interp: &str) -> Vec<u8> {
        let mut b = vec![0u8; 0x40 + 2 * 56];
        b[..6].copy_from_slice(b"\x7fELF\x02\x01");
        b[0x20..0x28].copy_from_slice(&0x40u64.to_le_bytes());
        b[0x36..0x38].copy_from_slice(&56u16.to_le_bytes());
        b[0x38..0x3a].copy_from_slice(&2u16.to_le_bytes());
        b[0x40..0x44].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
        let ph = 0x40 + 56;
        let off = b.len() as u64;
        b[ph..ph + 4].copy_from_slice(&3u32.to_le_bytes()); // PT_INTERP
        b[ph + 8..ph + 16].copy_from_slice(&off.to_le_bytes());
        b[ph + 32..ph + 40].copy_from_slice(&(interp.len() as u64 + 1).to_le_bytes());
        b.extend_from_slice(interp.as_bytes());
        b.push(0);
        b
    }

    #[test]
    fn reads_the_elf_interpreter() {
        assert_eq!(
            elf_interp(&elf_with_interp("/lib/ld-linux-aarch64.so.1")).as_deref(),
            Some("/lib/ld-linux-aarch64.so.1")
        );
        assert_eq!(elf_interp(b"#!/bin/sh\n"), None);
        let mut cut = elf_with_interp("/lib/ld-musl-aarch64.so.1");
        cut.truncate(0x50);
        assert_eq!(elf_interp(&cut), None);
    }

    #[test]
    fn glibc_and_musl_loaders() {
        let d = tempfile::tempdir().unwrap();
        let glibc = d.path().join("glibc");
        fs::write(&glibc, elf_with_interp("/lib/ld-linux-aarch64.so.1")).unwrap();
        assert!(runs_on_glibc(&glibc));
        let musl = d.path().join("musl");
        fs::write(&musl, elf_with_interp("/lib/ld-musl-aarch64.so.1")).unwrap();
        assert!(!runs_on_glibc(&musl));
        // gcompat: an ld-linux name that is a link to musl's loader.
        let loader = d.path().join("ld-musl-x86_64.so.1");
        fs::write(&loader, b"").unwrap();
        let alias = d.path().join("ld-linux-x86-64.so.2");
        std::os::unix::fs::symlink(&loader, &alias).unwrap();
        let gcompat = d.path().join("gcompat");
        fs::write(&gcompat, elf_with_interp(alias.to_str().unwrap())).unwrap();
        assert!(!runs_on_glibc(&gcompat));
        assert!(!runs_on_glibc(&d.path().join("missing")));
    }

    fn child_lock() -> std::sync::MutexGuard<'static, ()> {
        CHILD_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn live_bus_is_shared_not_replaced() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("bus");
        let _live = UnixListener::bind(&p).unwrap();
        assert!(start_bus(&p, "user", "DROIDC_TEST_SHARED_BUS").is_none());
        assert_eq!(
            std::env::var("DROIDC_TEST_SHARED_BUS").unwrap(),
            format!("unix:path={}", p.display())
        );
        UnixStream::connect(&p).expect("the original listener still owns the socket");
    }

    #[test]
    fn the_system_bus_activates_only_the_listed_services_as_us() {
        let d = tempfile::tempdir().unwrap();
        let services = d.path().join("system-services");
        fs::create_dir_all(&services).unwrap();
        let out = d.path().join("activated");
        fs::write(
            services.join("org.freedesktop.Flatpak.SystemHelper.service"),
            format!(
                "[D-BUS Service]\nName=org.freedesktop.Flatpak.SystemHelper\n\
                 Exec=/bin/sh -c 'echo \"$FLATPAK_DISABLE_REVOKEFS $DBUS_SYSTEM_BUS_ADDRESS $(id -u)\" > {}'\n\
                 User=root\nSystemdService=flatpak-system-helper.service\n",
                out.display()
            ),
        )
        .unwrap();
        fs::write(
            services.join("org.freedesktop.UDisks2.service"),
            "[D-BUS Service]\nName=org.freedesktop.UDisks2\nExec=/bin/false\nUser=root\n",
        )
        .unwrap();
        let run = d.path().join("run");
        fs::create_dir_all(&run).unwrap();
        let sock = run.join("system_bus_socket");
        let config = system_bus_config(&sock, &services).unwrap();
        let copied = fs::read_to_string(
            run.join("droidc-system-services/org.freedesktop.Flatpak.SystemHelper.service"),
        )
        .unwrap();
        assert!(
            copied.contains("Exec=/usr/bin/env FLATPAK_DISABLE_REVOKEFS=1 /bin/sh"),
            "{copied}"
        );
        assert!(
            !copied.contains("User=") && !copied.contains("SystemdService="),
            "{copied}"
        );
        assert!(!run
            .join("droidc-system-services/org.freedesktop.UDisks2.service")
            .exists());

        let Some(bin) = find_in_path("dbus-daemon") else {
            eprintln!("skipping activation: no dbus-daemon");
            return;
        };
        let (addr, bus) = start_dbus(&sock, &bin, &config, "DBUS_SYSTEM_BUS_ADDRESS").unwrap();
        let _bus = crate::test_support::ChildGuard(bus);
        let c = zbus::blocking::connection::Builder::address(addr.as_str())
            .unwrap()
            .build()
            .unwrap();
        let name = |n: &'static str| zbus::names::WellKnownName::try_from(n).unwrap();
        // The stand-in exits without taking the name, so the call only fails at the bus's start
        // timeout; it is enough that it ran, as us, told where the system bus is.
        {
            let c = c.clone();
            std::thread::spawn(move || {
                let dbus = zbus::blocking::fdo::DBusProxy::new(&c).unwrap();
                let _ = dbus.start_service_by_name(name("org.freedesktop.Flatpak.SystemHelper"), 0);
            });
        }
        let dbus = zbus::blocking::fdo::DBusProxy::new(&c).unwrap();
        assert!(dbus
            .start_service_by_name(name("org.freedesktop.UDisks2"), 0)
            .is_err());
        let mut got = String::new();
        for _ in 0..100 {
            got = fs::read_to_string(&out).unwrap_or_default();
            if !got.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let addr = format!("1 unix:path={},", sock.display());
        let uid = format!(" {}", rustix::process::getuid().as_raw());
        assert!(
            got.starts_with(&addr) && got.trim_end().ends_with(&uid),
            "the helper's service ran with {got:?}"
        );
    }

    #[test]
    fn machine_id_is_filled_once() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("machine-id");
        for initial in [
            None,
            Some(""),
            Some("uninitialized\n"),
            Some("0".repeat(32).as_str()),
        ] {
            match initial {
                Some(c) => fs::write(&p, c).unwrap(),
                None => {
                    let _ = fs::remove_file(&p);
                }
            }
            assert!(ensure_machine_id(&p).unwrap());
            let id = fs::read_to_string(&p).unwrap();
            assert!(is_valid_machine_id(&id), "{id:?}");
            assert_eq!(id.len(), 33);
            assert!(!ensure_machine_id(&p).unwrap());
            assert_eq!(fs::read_to_string(&p).unwrap(), id);
        }
    }

    #[test]
    fn systemd_mode_resolution() {
        let d = tempfile::tempdir().unwrap();
        let (sd, shim) = (d.path().join("systemd"), d.path().join("cgshim.so"));
        let none = |m| resolve_systemd(m, &sd, &shim).unwrap();
        assert_eq!(none(SystemdMode::Off), None);
        assert_eq!(none(SystemdMode::Auto), None);
        assert_eq!(
            resolve_systemd(SystemdMode::On, &sd, &shim)
                .unwrap_err()
                .kind,
            crate::error::ErrorKind::NotFound
        );
        fs::write(&sd, "").unwrap();
        assert_eq!(none(SystemdMode::Auto), None, "systemd alone is not enough");
        fs::write(&shim, "").unwrap();
        assert_eq!(none(SystemdMode::Off), None);
        assert_eq!(none(SystemdMode::Auto), Some(shim.clone()));
        assert_eq!(none(SystemdMode::On), Some(shim));
    }

    #[test]
    fn systemd_prerequisites_are_created_once() {
        let d = tempfile::tempdir().unwrap();
        let (run, cg) = (d.path().join("run"), d.path().join("cgroup"));
        assert!(prepare_systemd(&run, &cg).unwrap());
        assert!(run.join("systemd/system").is_dir());
        for f in CGROUP_ROOT_FILES {
            assert!(cg.join(f).is_file(), "{f}");
        }
        // existing content is not clobbered
        fs::write(cg.join("cgroup.events"), "populated 0\n").unwrap();
        prepare_systemd(&run, &cg).unwrap();
        assert_eq!(
            fs::read_to_string(cg.join("cgroup.events")).unwrap(),
            "populated 0\n"
        );
    }

    #[test]
    fn graphical_target_unit_is_written_and_pulls_both_targets_in() {
        let d = tempfile::tempdir().unwrap();
        assert!(write_graphical_target(d.path()));
        let body =
            fs::read_to_string(d.path().join("systemd/user").join(GRAPHICAL_TARGET)).unwrap();
        let lines: Vec<_> = body.lines().collect();
        assert!(lines.contains(&"Wants=graphical-session-pre.target"));
        assert!(lines.contains(&"Wants=graphical-session.target"));
        assert!(lines.contains(&"Before=graphical-session.target"));
        assert!(lines
            .contains(&"PropagatesStopTo=graphical-session.target graphical-session-pre.target"));
    }

    #[test]
    fn unsupported_user_units_are_masked_only_without_their_kernel_features() {
        let d = tempfile::tempdir().unwrap();
        let units = d.path().join("systemd/user");
        configure_user_units(d.path(), true, false).unwrap();
        for name in [
            "podman-auto-update.timer",
            "podman-auto-update.service",
            "xdg-document-portal.service",
        ] {
            assert_eq!(
                fs::read_link(units.join(name)).unwrap(),
                PathBuf::from("/dev/null")
            );
        }
        configure_user_units(d.path(), false, false).unwrap();
        assert!(!units.join("podman-auto-update.timer").exists());
        assert!(!units.join("podman-auto-update.service").exists());
        assert_eq!(
            fs::read_link(units.join("xdg-document-portal.service")).unwrap(),
            PathBuf::from("/dev/null")
        );
        configure_user_units(d.path(), true, true).unwrap();
        assert!(!units.join("xdg-document-portal.service").exists());
        // A supported image's runtime override is not replaced or removed.
        let portal = units.join("xdg-document-portal.service");
        fs::write(&portal, "[Service]\nExecStart=/bin/true\n").unwrap();
        configure_user_units(d.path(), false, true).unwrap();
        assert_eq!(
            fs::read_to_string(portal).unwrap(),
            "[Service]\nExecStart=/bin/true\n"
        );
    }

    #[test]
    fn a_gnome_logout_does_not_restart_the_containers_bus() {
        let d = tempfile::tempdir().unwrap();
        configure_user_units(d.path(), false, true).unwrap();
        assert_eq!(
            fs::read_link(
                d.path()
                    .join("systemd/user/gnome-session-restart-dbus.service")
            )
            .unwrap(),
            std::path::Path::new("/dev/null")
        );
    }

    #[test]
    fn portal_backends_are_conditioned_on_a_display_and_follow_the_session() {
        let d = tempfile::tempdir().unwrap();
        configure_user_units(d.path(), true, false).unwrap();
        for name in PORTAL_BACKENDS {
            let at = d.path().join(format!(
                "systemd/user/{name}.d/droidc-graphical-session.conf"
            ));
            let body = fs::read_to_string(&at).unwrap();
            let lines: Vec<_> = body.lines().collect();
            assert!(lines.contains(&"After=graphical-session.target"));
            assert!(lines.contains(&"PartOf=graphical-session.target"));
            assert!(lines.contains(&"ConditionEnvironment=|WAYLAND_DISPLAY"));
            assert!(lines.contains(&"ConditionEnvironment=|DISPLAY"));
            assert!(
                !body.contains("Wants="),
                "headless activation must not start the target"
            );
            assert!(
                !body.contains("Requires="),
                "headless activation must not fail a dependency"
            );
        }
        configure_user_units(d.path(), true, false).unwrap();
    }

    #[test]
    fn the_portal_frontend_has_no_start_limit() {
        let d = tempfile::tempdir().unwrap();
        for _ in 0..2 {
            configure_user_units(d.path(), true, false).unwrap();
            let at = d.path().join(format!(
                "systemd/user/{PORTAL_FRONTEND}.d/{PORTAL_FRONTEND_DROPIN}"
            ));
            let body = fs::read_to_string(at).unwrap();
            let mut section = "";
            let mut limit = None;
            for line in body.lines() {
                if line.starts_with('[') {
                    section = line;
                } else if let Some(v) = line.strip_prefix("StartLimitIntervalSec=") {
                    limit = Some((section, v));
                }
            }
            // Zero disables the limit, and systemd reads the key in [Unit] only.
            assert_eq!(limit, Some(("[Unit]", "0")));
        }
        // The systemd stand-in reads it the same way (rookery's start limits): over an image unit
        // with a limit of its own, the drop-in turns it off.
        let image = d.path().join("image");
        fs::create_dir_all(&image).unwrap();
        fs::write(
            image.join(PORTAL_FRONTEND),
            "[Unit]\nStartLimitIntervalSec=10\nStartLimitBurst=5\n[Service]\nExecStart=/bin/true\n",
        )
        .unwrap();
        let loader = rookery::Loader::new(rookery::SearchPath::from_dirs([
            d.path().join("systemd/user"),
            image,
        ]));
        let unit = loader.load_str(PORTAL_FRONTEND).unwrap();
        assert_eq!(unit.dropins.len(), 1, "{:?}", unit.dropins);
        let (limit, warnings) = rookery::limits::StartLimit::read(&unit);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(!limit.enabled(), "{limit:?}");
    }

    #[test]
    fn compatibility_masks_do_not_claim_or_remove_a_users_runtime_masks() {
        let d = tempfile::tempdir().unwrap();
        let units = d.path().join("systemd/user");
        fs::create_dir_all(&units).unwrap();
        for name in ["podman-auto-update.timer", "xdg-document-portal.service"] {
            std::os::unix::fs::symlink("/dev/null", units.join(name)).unwrap();
        }
        configure_user_units(d.path(), true, false).unwrap();
        configure_user_units(d.path(), false, true).unwrap();
        for name in ["podman-auto-update.timer", "xdg-document-portal.service"] {
            assert_eq!(
                fs::read_link(units.join(name)).unwrap(),
                PathBuf::from("/dev/null")
            );
            assert!(!d.path().join("droidc/masked-units").join(name).exists());
        }
        assert!(
            !units.join("podman-auto-update.service").exists(),
            "only our mask is undone"
        );
    }

    #[test]
    fn graphical_announcement_is_serialized_with_session_end() {
        let d = tempfile::tempdir().unwrap();
        let record = SessionRecord::new(d.path());
        let ended = std::sync::Arc::clone(&record.ended);
        let announcement = SessionRecord::active(&ended).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            tx.send("starting shutdown").unwrap();
            record.end();
            tx.send("ended").unwrap();
        });
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            "starting shutdown"
        );
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(50)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout),
            "shutdown must wait until the announcement finishes"
        );
        drop(announcement);
        assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), "ended");
        thread.join().unwrap();
        assert!(
            SessionRecord::active(&ended).is_none(),
            "no announcement after shutdown"
        );
    }

    #[test]
    fn reaping_a_journal_follower_preserves_the_bus_owner() {
        let _lock = CHILD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut follower = Command::new("sleep").arg("60").spawn().unwrap();
        let follower_pid = follower.id();
        let owner = Command::new("sleep").arg("60").spawn().unwrap();
        let owner_pid = owner.id();
        follower.kill().unwrap();
        follower.wait().unwrap();
        let mut svc = UserServices {
            children: vec![follower, owner],
            journal: None,
            journal_forwarder: Some(follower_pid),
            owner: Some(1),
            shim: None,
            systemd: false,
            bus: String::new(),
            system_bus: None,
            documents: None,
            documents_retry: false,
        };
        assert!(!svc.reaped(follower_pid));
        assert_eq!(svc.journal_forwarder, None);
        assert_eq!(svc.owner, Some(0));
        assert_eq!(svc.children[0].id(), owner_pid);
        assert!(
            !svc.reaped(follower_pid),
            "a reaped pid must no longer be tracked"
        );
        svc.stop();
        assert!(svc.children.is_empty());
        assert_eq!(svc.owner, None);
    }

    #[test]
    fn shim_mapping_is_read_from_proc() {
        // our own process has no shim mapped, and its mappings are readable
        assert_eq!(shim_mapped(std::process::id()), Some(false));
        assert_eq!(shim_mapped(u32::MAX), None);
    }

    #[test]
    fn stale_sockets_are_retired_and_live_ones_are_not() {
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("bus");
        // nothing there: fine
        assert!(retire_stale_socket(&sock, Duration::from_millis(200)));
        // a socket file nobody listens on (the listener was dropped): removed
        drop(UnixListener::bind(&sock).unwrap());
        assert!(sock.exists());
        assert!(retire_stale_socket(&sock, Duration::from_millis(200)));
        assert!(!sock.exists());
        // a live listener is waited on and then left alone
        let live = UnixListener::bind(&sock).unwrap();
        assert!(!retire_stale_socket(&sock, Duration::from_millis(300)));
        assert!(sock.exists());
        // ... and is retired once it goes away while we wait
        let t = std::thread::spawn({
            let sock = sock.clone();
            move || retire_stale_socket(&sock, Duration::from_secs(5))
        });
        std::thread::sleep(Duration::from_millis(300));
        drop(live);
        assert!(t.join().unwrap());
        assert!(!sock.exists());
    }

    #[test]
    fn stale_manager_state_is_cleared_but_the_overrides_stay() {
        let d = tempfile::tempdir().unwrap();
        let base = d.path().join("systemd");
        for sub in ["generator.late", "generator", "transient", "user", "system"] {
            fs::create_dir_all(base.join(sub)).unwrap();
            fs::write(base.join(sub).join("x"), "").unwrap();
        }
        clear_stale_manager_state(d.path());
        for gone in ["generator.late", "generator", "transient"] {
            assert!(!base.join(gone).exists(), "{gone}");
        }
        for kept in ["user", "system"] {
            assert!(base.join(kept).join("x").exists(), "{kept}");
        }
    }

    #[test]
    fn session_services_replace_the_images_units() {
        let svcs = vec![
            vec!["/usr/bin/pipewire".to_string(), "-c".into(), "x".into()],
            vec!["wireplumber".to_string()],
            vec!["/usr/bin/pipewire".to_string()],
            vec![],
        ];
        assert_eq!(
            units_replaced_by_services(&svcs),
            [
                "pipewire.service",
                "pipewire.socket",
                "pipewire-pulse.service",
                "pipewire-pulse.socket",
                "wireplumber.service",
                "wireplumber.socket",
            ]
        );
        assert!(units_replaced_by_services(&[]).is_empty());
        let d = tempfile::tempdir().unwrap();
        let names = units_replaced_by_services(&svcs);
        assert_eq!(mask_units(d.path(), &names), 6);
        assert_eq!(
            fs::read_link(d.path().join("systemd/user/pipewire.socket")).unwrap(),
            std::path::PathBuf::from("/dev/null")
        );
        assert_eq!(mask_units(d.path(), &names), 6, "idempotent");
    }

    #[test]
    fn a_shell_wrapper_replaces_the_units_of_what_it_execs() {
        // Selkie's PipeWire service: a copy of the config with the access socket opened, then exec.
        let script = r#"for f in /etc/pipewire/pipewire.conf /usr/share/pipewire/pipewire.conf; do [ -r "$f" ] || continue; c="${XDG_RUNTIME_DIR:-/tmp}/pipewire-selkie.conf"; sed 's/x/y/' "$f" > "$c" && grep -q '^access' "$c" && exec pipewire -c "$c"; done; exec pipewire"#;
        let svcs = vec![
            vec!["sh".to_string(), "-c".into(), script.into()],
            vec!["wireplumber".to_string()],
        ];
        assert_eq!(
            units_replaced_by_services(&svcs),
            [
                "pipewire.service",
                "pipewire.socket",
                "pipewire-pulse.service",
                "pipewire-pulse.socket",
                "wireplumber.service",
                "wireplumber.socket",
            ]
        );
        assert_eq!(
            service_programs(&[
                "/bin/sh".into(),
                "-c".into(),
                "exec /usr/bin/foo --x".into()
            ]),
            ["foo"]
        );
        // A shell that execs nothing, or is not run with -c, is itself.
        assert_eq!(
            service_programs(&["sh".into(), "-c".into(), "true".into()]),
            ["sh"]
        );
        assert_eq!(service_programs(&["sh".into(), "script.sh".into()]), ["sh"]);
        assert!(service_programs(&[]).is_empty());
    }

    #[test]
    fn dbus_daemon_replaces_the_broker_unit_when_present() {
        let d = tempfile::tempdir().unwrap();
        let (run, units) = (d.path().join("run"), d.path().join("units"));
        fs::create_dir_all(&units).unwrap();
        let Some(bin) = dbus_daemon_bin() else {
            let why = prefer_dbus_daemon(&run, &units).unwrap_err();
            assert!(why.contains("no dbus-daemon"), "{why}");
            assert!(!run.join("systemd/user").exists());
            return;
        };
        let dest = run.join("systemd/user");
        let dropin = |name: &str| dest.join(format!("{name}.d")).join(DBUS_DAEMON_DROPIN);
        // No dbus-daemon unit in the image (#173): no aliases, but the drop-ins still route the
        // broker's unit, under whichever name it loads, to dbus-daemon.
        prefer_dbus_daemon(&run, &units).unwrap();
        assert!(fs::symlink_metadata(dest.join("dbus.service")).is_err());
        for name in ["dbus.service", "dbus-broker.service"] {
            let conf = fs::read_to_string(dropin(name)).unwrap();
            assert!(conf.contains("Type=simple\n"), "{conf}");
            assert!(
                conf.contains("ExecStart=\n"),
                "resets the broker's command: {conf}"
            );
            assert!(
                conf.contains(&format!(
                    "ExecStart={} --session --address=systemd:",
                    bin.display()
                )),
                "{conf}"
            );
        }
        fs::write(units.join("dbus-daemon.service"), "").unwrap();
        prefer_dbus_daemon(&run, &units).unwrap();
        prefer_dbus_daemon(&run, &units).expect("idempotent");
        assert_eq!(
            fs::read_link(dest.join("dbus.service")).unwrap(),
            units.join("dbus-daemon.service")
        );
        assert_eq!(
            fs::read_link(dest.join("dbus-broker.service")).unwrap(),
            units.join("dbus-daemon.service"),
            "dbus.socket names the broker unit, so it must resolve to the daemon"
        );
        assert!(dropin("dbus-broker.service").is_file());
    }

    #[test]
    fn a_socket_nobody_answers_on_is_not_a_bus() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("bus");
        assert!(!bus_answers(&path, Duration::from_millis(200)), "no socket");
        // What systemd holds for a failed bus unit: connections queue, nothing replies.
        let listener = UnixListener::bind(&path).unwrap();
        let t = std::time::Instant::now();
        assert!(!bus_answers(&path, Duration::from_millis(300)));
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "bounded by the timeout"
        );
        // A bus replies to the greeting (on a socket of its own: the one above still queues).
        drop(listener);
        let path = d.path().join("bus2");
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let (mut c, _) = listener.accept().unwrap();
            let mut buf = [0u8; 64];
            let n = c.read(&mut buf).unwrap();
            assert!(buf[..n].starts_with(b"\0AUTH EXTERNAL "), "{:?}", &buf[..n]);
            c.write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")
                .unwrap();
        });
        assert!(bus_answers(&path, Duration::from_secs(5)));
        server.join().unwrap();
    }

    #[test]
    fn a_real_dbus_daemon_answers() {
        let Some(bin) = dbus_daemon_bin() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("bus");
        let _daemon = crate::test_support::BusGuard::spawn_program(
            &bin,
            [
                std::ffi::OsString::from("--session"),
                "--nofork".into(),
                "--nopidfile".into(),
                format!("--address=unix:path={}", path.display()).into(),
            ],
            false,
        )
        .unwrap();
        let up = wait_for_socket(&path, Duration::from_secs(10));
        let answered = up && bus_answers(&path, Duration::from_secs(10));
        assert!(up && answered);
    }

    #[test]
    fn sessions_that_run_gnome_session_own_the_graphical_target() {
        let runs =
            |a: &[&str]| runs_gnome_session(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(runs(&["env", "WLR_BACKENDS=wayland", "phosh-session"]));
        assert!(runs(&["/usr/bin/gnome-session", "--session=gnome"]));
        assert!(runs(&["phoc", "-C", "/r/phoc.ini", "-E", "phosh-session"]));
        assert!(runs(&["sh", "-c", "exec '/usr/bin/gnome-session'"]));
        assert!(!runs(&["gnome-shell", "--headless"]));
        assert!(!runs(&["startplasma-wayland"]));
        assert!(!runs(&["env", "X=1", "gnome-session-quit"]));

        let phosh = ["phosh-session".to_string()];
        assert_eq!(GraphicalTarget::of(true, &phosh), GraphicalTarget::Session);
        assert_eq!(GraphicalTarget::of(false, &phosh), GraphicalTarget::None);
        assert_eq!(
            GraphicalTarget::of(true, &["gnome-shell".to_string()]),
            GraphicalTarget::Droidc
        );
    }

    #[test]
    fn only_the_sessions_units_are_killed_when_it_ends() {
        let part_of =
            |a: &[&str]| part_of_session(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(part_of(&["gnome-session-initialized.target"]));
        assert!(part_of(&["graphical-session.target"]));
        assert!(!part_of(&[]));
        assert!(!part_of(&["podman.target"]));
    }

    #[test]
    fn user_manager_gets_the_shim_and_no_host_display() {
        let _lock = child_lock();
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("out");
        let fake = script(
            d.path(),
            "systemd",
            &format!(
                "echo \"$* $LD_PRELOAD $XDG_RUNTIME_DIR ${{WAYLAND_DISPLAY-unset}} ${{DISPLAY-unset}} ${{XAUTHORITY-unset}}\" > {}; exec sleep 5",
                out.display()
            ),
        );
        let previous =
            ["WAYLAND_DISPLAY", "DISPLAY", "XAUTHORITY"].map(|name| (name, std::env::var_os(name)));
        for (name, _) in &previous {
            std::env::set_var(name, "host-display");
        }
        let mut child = start_systemd_user(
            std::path::Path::new(&fake),
            std::path::Path::new("/x/cgshim.so"),
            d.path(),
        )
        .unwrap();
        for (name, value) in previous {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
        std::thread::sleep(Duration::from_millis(300));
        let got = fs::read_to_string(&out).unwrap();
        assert_eq!(
            got.trim(),
            format!(
                "--user --log-target=journal /x/cgshim.so {} unset unset unset",
                d.path().display()
            )
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn login_session_is_exported_as_pam_systemd_would() {
        let _lock = child_lock();
        let names = ["XDG_SESSION_ID", "XDG_SEAT", "XDG_SESSION_CLASS"];
        let previous = names.map(|name| (name, std::env::var_os(name)));
        // What the user manager would start with if it were started from a bare environment.
        for name in names {
            std::env::remove_var(name);
        }
        export_login_session();
        let got = names.map(|name| std::env::var(name).unwrap_or_default());
        for (name, value) in previous {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
        // The class login1 reports, so units conditioned on `XDG_SESSION_CLASS=user` start (#339).
        assert_eq!(got, ["1", "seat0", "user"]);
    }

    #[test]
    fn adds_pipewire_pulse_after_pipewire() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let pulse = || Some("pipewire-pulse".to_string());
        let pw = vec![v(&["pipewire"]), v(&["wireplumber"])];
        let got = session_services(&pw, pulse());
        assert_eq!(got.last().unwrap(), &v(&["pipewire-pulse"]));
        assert_eq!(got.len(), 3);
        // a shell wrapper counts by what it execs
        let wrapped = vec![v(&["sh", "-c", "c=x; exec pipewire -c \"$c\""])];
        assert_eq!(session_services(&wrapped, pulse()).len(), 2);
        // already there, not in the image, or no PipeWire: as given
        let with = vec![v(&["pipewire"]), v(&["/usr/bin/pipewire-pulse"])];
        assert_eq!(session_services(&with, pulse()), with);
        assert_eq!(session_services(&pw, None), pw);
        let none = vec![v(&["foot", "--server"])];
        assert_eq!(session_services(&none, pulse()), none);
    }

    #[test]
    fn restarts_only_early_failures() {
        let _lock = child_lock();
        let start = |argv: &[&str]| {
            let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
            Service {
                name: service_name(&argv),
                child: spawn(&argv, &[]).unwrap(),
                argv,
                env: vec![("WAYLAND_DISPLAY".into(), Some("wayland-0".into()))],
                started: Instant::now(),
                restarts: 0,
                ends_session: false,
            }
        };
        let mut s = start(&["false"]);
        for n in 1..=MAX_RESTARTS {
            let _ = s.child.wait();
            let pid = s.child.id();
            s.exited(Some(1), None);
            assert_eq!(s.restarts, n);
            assert_ne!(s.child.id(), pid, "restarted");
        }
        let _ = s.child.wait();
        let pid = s.child.id();
        s.exited(Some(1), None);
        assert_eq!((s.restarts, s.child.id()), (MAX_RESTARTS, pid), "gave up");
        // killed by a signal counts as a failure
        let mut s = start(&["false"]);
        let _ = s.child.wait();
        s.exited(None, Some(11));
        assert_eq!(s.restarts, 1);
        let _ = s.child.wait();
        // exiting 0 is meant, even at once
        let mut s = start(&["true"]);
        let _ = s.child.wait();
        let pid = s.child.id();
        s.exited(Some(0), None);
        assert_eq!((s.restarts, s.child.id()), (0, pid));
        // one that ran past the first seconds stays stopped
        let mut s = start(&["false"]);
        let _ = s.child.wait();
        s.started = Instant::now() - EARLY_EXIT;
        let pid = s.child.id();
        s.exited(Some(1), None);
        assert_eq!((s.restarts, s.child.id()), (0, pid));
    }

    #[test]
    fn services_started_later_are_watched_until_closed() {
        let _lock = child_lock();
        let svcs = Services::new();
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("env");
        let argv = vec![
            "sh".to_string(),
            "-c".into(),
            format!("echo $GSD_TEST > {}; exit 1", out.display()),
        ];
        let reap = |pid: u32| {
            rustix::process::waitpid(
                Some(rustix::process::Pid::from_raw(pid as i32).unwrap()),
                rustix::process::WaitOptions::empty(),
            )
            .unwrap()
            .unwrap()
            .1
            .exit_status()
        };
        assert!(svcs
            .start(
                "t".into(),
                argv.clone(),
                vec![("GSD_TEST".into(), Some("x11".into()))]
            )
            .unwrap());
        let pid = svcs.lock().0[0].child.id();
        let code = reap(pid);
        assert_eq!(fs::read_to_string(&out).unwrap().trim(), "x11");
        // reaped: logged and restarted (it failed at once)
        assert_eq!(svcs.reaped(pid, code, None), Reaped::Watched);
        assert_eq!(svcs.lock().0[0].restarts, 1);
        assert_eq!(svcs.reaped(1, Some(0), None), Reaped::NotOurs);
        // the session manager's log-out exit ends the session; another exit of it is a failure
        let sm = vec![
            "sh".to_string(),
            "-c".into(),
            format!("exit {}", crate::session_manager::LOGGED_OUT),
        ];
        assert!(svcs.start("session-manager".into(), sm, vec![]).unwrap());
        svcs.last_ends_session();
        let sm_pid = svcs.lock().0[1].child.id();
        let code = reap(sm_pid);
        assert_eq!(svcs.reaped(sm_pid, code, None), Reaped::LoggedOut);
        let restarted = svcs.lock().0[0].child.id();
        let pids = svcs.close();
        assert_eq!(pids.len(), 2);
        assert!(!svcs.start("late".into(), argv, vec![]).unwrap(), "closed");
        let code = reap(restarted);
        assert_eq!(
            svcs.reaped(restarted, code, None),
            Reaped::Watched,
            "no restart once closed"
        );
        assert_eq!(svcs.lock().0[0].restarts, 1);
    }

    #[test]
    fn waits_for_a_socket_to_accept() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("bus");
        assert!(!wait_for_socket(&p, Duration::from_millis(200)));
        let _l = UnixListener::bind(&p).unwrap();
        assert!(wait_for_socket(&p, Duration::from_millis(200)));
    }

    fn script(dir: &std::path::Path, name: &str, body: &str) -> String {
        let p = dir.join(name);
        fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        p.display().to_string()
    }

    fn session_opts(root: &std::path::Path, spec: SessionSpec) -> Opts {
        session::write_override(&crate::layout::Root::new(root), &spec).unwrap();
        Opts {
            session: Some(SessionOpts {
                root: crate::layout::Root::new(root),
                id: None,
                params: session::Params {
                    width: 640,
                    height: 480,
                    ..Default::default()
                },
            }),
            ..Default::default()
        }
    }

    /// One test: `wait` reaps any child of the process, so supervisor runs must not overlap.
    #[test]
    fn graphical_sessions() {
        let _lock = child_lock();
        let d = tempfile::tempdir().unwrap();
        let run = d.path().join("run");
        fs::create_dir_all(&run).unwrap();
        std::env::set_var("XDG_RUNTIME_DIR", &run);
        // A bus that answers is used as given (no user services started for it).
        let bus = d.path().join("bus");
        let _bus = UnixListener::bind(&bus).unwrap();
        std::env::set_var(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}", bus.display()),
        );
        std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent");
        let previous = ["DISPLAY", "WAYLAND_DISPLAY"].map(|name| (name, std::env::var_os(name)));
        std::env::remove_var("DISPLAY");
        std::env::set_var("WAYLAND_DISPLAY", "wayland-0");
        std::env::set_var("DROIDC_X11_TMP", d.path().join("tmp"));
        // The real stand-ins would run this test binary, and stopping it as a session ends can cut
        // its coverage profile short (llvm-profdata then refuses to merge any).
        for (var, name) in [
            ("DROIDC_LOGIN1", "login1"),
            ("DROIDC_POLKIT", "polkit"),
            ("DROIDC_SYSTEM_SETTINGS", "system-settings"),
        ] {
            std::env::set_var(var, script(d.path(), name, "exec sleep 30"));
        }
        // a dead session's socket is cleared before the compositor starts
        let stale = run.join("wayland-1");
        drop(UnixListener::bind(&stale).unwrap());
        let o = |n: &str| d.path().join(n).display().to_string();
        let svc = script(
            d.path(),
            "svc",
            &format!("echo up > {}; exec sleep 30", o("svc.out")),
        );
        // #66: a service that dies at once is restarted; what follows PipeWire waits for its socket;
        // pipewire-pulse is added after PipeWire.
        let crash = script(
            d.path(),
            "crash",
            &format!(
                "n=$(cat {f} 2>/dev/null || echo 0); echo $((n+1)) > {f}; [ \"$n\" -ge 1 ] && exec sleep 30; exit 1",
                f = o("crash.count")
            ),
        );
        fs::create_dir_all(d.path().join("pw")).unwrap();
        let pipewire = script(&d.path().join("pw"), "pipewire", "exec sleep 30");
        let after = script(
            d.path(),
            "after",
            &format!(
                "[ -S \"$XDG_RUNTIME_DIR/pipewire-0\" ] && echo socket > {o} || echo none > {o}; exec sleep 30",
                o = o("after.out")
            ),
        );
        let pulse = script(
            d.path(),
            "pulse",
            &format!("echo pulse > {}; exec sleep 30", o("pulse.out")),
        );
        std::env::set_var("DROIDC_PIPEWIRE_PULSE", &pulse);
        let pw_sock = run.join("pipewire-0");
        let binder = std::thread::spawn({
            let pw_sock = pw_sock.clone();
            move || {
                std::thread::sleep(Duration::from_millis(400));
                UnixListener::bind(&pw_sock).unwrap()
            }
        });
        let comp = script(
            d.path(),
            "comp",
            &format!(
                "echo \"$* ${{WAYLAND_DISPLAY:-unset}} $XDG_SESSION_TYPE $XDG_CURRENT_DESKTOP\" > {}; exec sleep 30",
                o("comp.out")
            ),
        );

        // nested: the session compositor gets the host display; a given command ends the session
        let spec = SessionSpec {
            name: Some("Test".into()),
            renderer: Renderer::Wayland,
            exec: vec![
                comp.clone(),
                "--display={wayland_display}".into(),
                "{width}x{height}".into(),
            ],
            services: vec![vec![svc.clone()], vec![crash], vec![pipewire], vec![after]],
            form_factors: vec![],
        };
        let opts = session_opts(d.path(), spec.clone());
        let t0 = std::time::Instant::now();
        let code =
            supervise_with(&["sh".into(), "-c".into(), "sleep 1; exit 5".into()], &opts).unwrap();
        let _pw = binder.join().unwrap();
        assert_eq!(
            fs::read_to_string(o("crash.count")).unwrap().trim(),
            "2",
            "an early exit is restarted once it stays up"
        );
        assert_eq!(fs::read_to_string(o("after.out")).unwrap().trim(), "socket");
        assert_eq!(fs::read_to_string(o("pulse.out")).unwrap().trim(), "pulse");
        drop(_pw);
        let _ = fs::remove_file(&pw_sock);
        std::env::remove_var("DROIDC_PIPEWIRE_PULSE");
        let spec = SessionSpec {
            services: vec![vec![svc.clone()]],
            ..spec
        };
        assert_eq!(code, 5);
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "children must be stopped, not waited for"
        );
        assert_eq!(
            fs::read_to_string(o("comp.out")).unwrap().trim(),
            "--display=wayland-0 640x480 wayland-0 wayland Test"
        );
        assert_eq!(fs::read_to_string(o("svc.out")).unwrap().trim(), "up");
        assert!(!stale.exists(), "stale wayland-1 swept");

        // nested, no command: the compositor's own exit ends the session
        let quick = script(d.path(), "quick", "exit 4");
        let opts = session_opts(
            d.path(),
            SessionSpec {
                exec: vec![quick.clone()],
                ..spec.clone()
            },
        );
        assert_eq!(supervise_with(&[], &opts).unwrap(), 4);

        // screencast: compositor without WAYLAND_DISPLAY, then the bridge with the host display
        let bridge = script(
            d.path(),
            "bridge",
            &format!(
                "echo \"$* $WAYLAND_DISPLAY\" > {}; sleep 0.5; exit 3",
                o("bridge.out")
            ),
        );
        std::env::set_var("DROIDC_BRIDGE", &bridge);
        // the real login1 would run the test binary; a stub that records its environment instead
        std::env::set_var(
            "DROIDC_LOGIN1",
            script(
                d.path(),
                "login1",
                &format!(
                    "echo \"$XDG_SESSION_ID $XDG_SEAT $XDG_SESSION_CLASS\" > {}; exec sleep 30",
                    o("login1.out")
                ),
            ),
        );
        std::env::set_var("DROIDC_POLKIT", script(d.path(), "polkit", "exec sleep 30"));
        std::env::set_var(
            "DROIDC_SYSTEM_SETTINGS",
            script(d.path(), "system-settings", "exec sleep 30"),
        );
        let opts = session_opts(
            d.path(),
            SessionSpec {
                renderer: Renderer::Screencast,
                services: vec![],
                ..spec.clone()
            },
        );
        assert_eq!(supervise_with(&[], &opts).unwrap(), 3);
        assert_eq!(
            fs::read_to_string(o("bridge.out")).unwrap().trim(),
            "--width 640 --height 480 --scale 1 wayland-0"
        );
        assert!(fs::read_to_string(o("comp.out"))
            .unwrap()
            .contains(" unset wayland Test"));
        assert_eq!(
            fs::read_to_string(o("login1.out")).unwrap().trim(),
            "1 seat0 user"
        );
        // a given command replaces the bridge
        let opts = session_opts(
            d.path(),
            SessionSpec {
                renderer: Renderer::Screencast,
                services: vec![],
                ..spec.clone()
            },
        );
        assert_eq!(
            supervise_with(&["sh".into(), "-c".into(), "exit 9".into()], &opts).unwrap(),
            9
        );

        let session_root = crate::layout::Root::new(d.path());
        let deployment = session_root.deployment("aaaa");
        let image_config = deployment.join("rootfs/etc/phosh/phoc.ini");
        fs::create_dir_all(image_config.parent().unwrap()).unwrap();
        fs::write(&image_config, "[output:WL-1]\nmode=360x720\n").unwrap();
        let record = crate::record::Deployment {
            id: "aaaa".into(),
            image_ref: "test".into(),
            manifest_digest: "sha256:test".into(),
            index_digest: None,
            config_digest: "sha256:test".into(),
            platform: "linux/amd64".into(),
            created: None,
            deployed_at: String::new(),
            session_label: None,
            labels: Default::default(),
            signature: crate::record::SignatureInfo::none(),
            insecure: true,
            stats: Default::default(),
            ownership: None,
        };
        crate::deploy::write_record(&deployment.join("deployment.json"), &record).unwrap();
        session_root.set_link("current", "aaaa").unwrap();
        let wlr = script(
            d.path(),
            "wlr",
            &format!(
                "printf '%s' \"${{WLR_BACKENDS-unset}}\" > {}; cat {} > {}",
                o("wlr.out"),
                o("phoc/phoc.ini"),
                o("phoc.out")
            ),
        );
        let mut phosh_opts = session_opts(
            d.path(),
            SessionSpec {
                name: Some("Phosh".into()),
                exec: vec![wlr],
                services: vec![],
                ..spec.clone()
            },
        );
        phosh_opts.session.as_mut().unwrap().params.scale = 1.5;
        crate::status::shell_spec(&session_root, crate::status::Launcher::Proot).unwrap();
        let saved_wlr = std::env::var_os("WLR_BACKENDS");
        std::env::remove_var("WLR_BACKENDS");
        assert_eq!(supervise_with(&[], &phosh_opts).unwrap(), 0);
        assert_eq!(fs::read_to_string(o("wlr.out")).unwrap(), "wayland");
        assert_eq!(
            fs::read_to_string(o("phoc.out")).unwrap(),
            "[output:WL-1]\nscale = 1.5\n"
        );
        assert_eq!(
            fs::read_to_string(&image_config).unwrap(),
            "[output:WL-1]\nmode=360x720\n"
        );
        std::env::set_var("WLR_BACKENDS", "headless");
        assert_eq!(supervise_with(&[], &phosh_opts).unwrap(), 0);
        assert_eq!(fs::read_to_string(o("wlr.out")).unwrap(), "headless");
        if let Some(value) = saved_wlr {
            std::env::set_var("WLR_BACKENDS", value);
        } else {
            std::env::remove_var("WLR_BACKENDS");
        }
        // A session that starts phoc itself is told which file to read; one that names its own keeps it.
        fs::create_dir(d.path().join("bin")).unwrap();
        let direct = script(
            &d.path().join("bin"),
            "phoc",
            &format!("printf '%s' \"$*\" > {}", o("args.out")),
        );
        let mut direct_opts = session_opts(
            d.path(),
            SessionSpec {
                name: Some("Phosh".into()),
                exec: vec![direct.clone(), "-E".into(), "phosh-session".into()],
                services: vec![],
                ..spec.clone()
            },
        );
        direct_opts.session.as_mut().unwrap().params.scale = 2.0;
        // No `shell-spec` prepared the file: the session makes it.
        fs::remove_dir_all(d.path().join("phoc")).unwrap();
        assert_eq!(supervise_with(&[], &direct_opts).unwrap(), 0);
        assert_eq!(
            fs::read_to_string(o("args.out")).unwrap(),
            format!("-C {} -E phosh-session", o("phoc/phoc.ini"))
        );
        assert_eq!(
            fs::read_to_string(o("phoc/phoc.ini")).unwrap(),
            "[output:WL-1]\nscale = 2\n"
        );
        let own_opts = session_opts(
            d.path(),
            SessionSpec {
                name: Some("Phosh".into()),
                exec: vec![direct, "-C".into(), "/mine.ini".into()],
                services: vec![],
                ..spec.clone()
            },
        );
        assert_eq!(supervise_with(&[], &own_opts).unwrap(), 0);
        assert_eq!(fs::read_to_string(o("args.out")).unwrap(), "-C /mine.ini");

        // The session's display is recorded for terminals once its own sockets answer, then removed.
        {
            let (run2, xtmp) = (run.clone(), d.path().join("tmp"));
            let opened = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(400));
                fs::create_dir_all(xtmp.join(".X11-unix")).unwrap();
                let w = UnixListener::bind(run2.join("wayland-1")).unwrap();
                let x = UnixListener::bind(xtmp.join(".X11-unix/X0")).unwrap();
                // Mutter's own, which is not for the session's programs.
                let own = UnixListener::bind(xtmp.join(".X11-unix/X1")).unwrap();
                let server = x.try_clone().unwrap();
                std::thread::spawn(move || {
                    for mut c in server.incoming().flatten() {
                        let _ = std::io::Write::write_all(&mut c, &[0]);
                    }
                });
                std::thread::sleep(Duration::from_millis(2500));
                (w, x, own)
            });
            std::env::set_var("XDG_CURRENT_DESKTOP", "GNOME");
            let opts = session_opts(d.path(), spec.clone());
            let seen = o("record.out");
            assert_eq!(
                supervise_with(
                    &[
                        "sh".into(),
                        "-c".into(),
                        format!(
                            "sleep 2; cat {}/{} > {seen}",
                            run.display(),
                            crate::session_env::FILE
                        )
                    ],
                    &opts,
                )
                .unwrap(),
                0
            );
            let record = fs::read_to_string(&seen).unwrap();
            assert!(record.contains("WAYLAND_DISPLAY=wayland-1\n"), "{record}");
            assert!(record.contains("DISPLAY=:0\n"), "{record}");
            assert!(record.contains("XDG_CURRENT_DESKTOP=Test\n"), "{record}");
            assert!(record.contains("XDG_SESSION_TYPE=wayland\n"), "{record}");
            assert!(
                !crate::session_env::path(&run).exists(),
                "the session removes its record when it ends"
            );

            // A terminal (no display of its own) started while that session runs gets its display.
            let (w, x, own) = opened.join().unwrap();
            crate::session_env::write(
                &run,
                1,
                &[
                    ("WAYLAND_DISPLAY", "wayland-1".to_string()),
                    ("DISPLAY", ":0".to_string()),
                    ("XDG_CURRENT_DESKTOP", "GNOME".to_string()),
                ],
            )
            .unwrap();
            std::env::remove_var("WAYLAND_DISPLAY");
            std::env::remove_var("XDG_CURRENT_DESKTOP");
            let term = o("terminal.out");
            let show = format!("echo \"$WAYLAND_DISPLAY $DISPLAY $XDG_CURRENT_DESKTOP\" > {term}");
            assert_eq!(
                supervise(&["sh".into(), "-c".into(), show.clone()]).unwrap(),
                0
            );
            assert_eq!(
                fs::read_to_string(&term).unwrap().trim(),
                "wayland-1 :0 GNOME"
            );
            // Once the session is gone its record means nothing.
            drop((w, x, own));
            assert_eq!(supervise(&["sh".into(), "-c".into(), show]).unwrap(), 0);
            assert_eq!(fs::read_to_string(&term).unwrap().trim(), "");
            let _ = fs::remove_file(crate::session_env::path(&run));
            let _ = fs::remove_file(run.join("wayland-1"));
            std::env::set_var("WAYLAND_DISPLAY", "wayland-0");
        }
        std::env::remove_var("DROIDC_BRIDGE");
        std::env::remove_var("DROIDC_LOGIN1");
        std::env::remove_var("DROIDC_POLKIT");
        std::env::remove_var("DROIDC_SYSTEM_SETTINGS");

        // --session without a configured session is not-found
        let empty = tempfile::tempdir().unwrap();
        let opts = Opts {
            session: Some(SessionOpts {
                root: crate::layout::Root::new(empty.path()),
                id: None,
                params: Default::default(),
            }),
            ..Default::default()
        };
        assert_eq!(
            supervise_with(&[], &opts).unwrap_err().kind,
            crate::error::ErrorKind::NotFound
        );

        // plain mode still works
        assert_eq!(
            supervise(&["sh".into(), "-c".into(), "exit 7".into()]).unwrap(),
            7
        );
        assert_eq!(
            supervise(&[
                "sh".into(),
                "-c".into(),
                "test -n \"$XDG_RUNTIME_DIR\"".into()
            ])
            .unwrap(),
            0
        );
        assert_eq!(
            supervise(&["definitely-not-a-command".into()])
                .unwrap_err()
                .kind,
            crate::error::ErrorKind::NotFound
        );

        for (name, value) in previous {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }
}
