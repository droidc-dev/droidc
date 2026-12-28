//! `status` and `shell-spec` work inside the guest with `DROIDC_ROOT` pointing at the bound root and
//! `DROIDC_CONTAINER` naming the container: they only follow the relative `current`/`previous`
//! symlinks. `shell-spec` also prepares runtime files needed by the launcher.

use crate::error::{Context, Error, Result};
use crate::layout::Root;
use crate::platform::Platform;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

fn rec(root: &Root, id: Option<String>) -> Value {
    id.and_then(|i| root.read_record(&i).ok())
        .map(|r| serde_json::to_value(r).unwrap())
        .unwrap_or(Value::Null)
}

pub fn status(root: &Root) -> Result<Value> {
    let platform = Platform::detect()
        .ok()
        .map(|p| serde_json::to_value(p).unwrap())
        .unwrap_or(Value::Null);
    let pending = root
        .read_pending()?
        .map(|p| serde_json::to_value(p).unwrap())
        .unwrap_or(Value::Null);
    Ok(json!({
        "version": crate::VERSION,
        "git_rev": crate::git_rev(),
        "root": root.path.display().to_string(),
        "container": root.container,
        "platform": platform,
        "current": rec(root, root.current_id()),
        "previous": rec(root, root.previous_id()),
        // Non-null only while an operation is in progress or was interrupted (recovered on next mutating command).
        "staged": pending,
        "user_services": user_services(root),
    }))
}

/// Inside the guest: the deployment the container's user services run on, and whether it is still
/// the current one (a switch leaves them on the old one until their sessions end). Null elsewhere.
fn user_services(root: &Root) -> Value {
    let Some(run) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) else {
        return Value::Null;
    };
    let Some(st) = crate::usersvc::running(Path::new(&run)) else {
        return Value::Null;
    };
    let current = st
        .deployment
        .as_deref()
        .map(|d| root.current_id().as_deref() == Some(d));
    json!({
        "systemd": st.systemd,
        "deployment": st.deployment,
        "current": current,
    })
}

pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// How Selkie enters the deployment. Selkie chooses: droidc runs as the app uid and cannot tell
/// whether a root launcher is available.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Launcher {
    /// ptrace-based, no root. Selkie adds the Android binds (`/dev`, `/proc`, ...).
    Proot,
    /// Real root (Magisk/KernelSU/Shizuku-as-root): new mount+pid namespace, the `mounts` below,
    /// the binds, then chroot. Native syscall speed, real cgroups for `systemd --user`.
    Chroot,
    /// No root and no tracer: `droidc-launch` maps each guest program itself and answers its path
    /// and identity system calls in-process (`docs/design/direct-launcher.md`). It takes proot's
    /// command line, and Selkie adds the same Android binds.
    Direct,
}

impl Launcher {
    pub fn parse(s: &str) -> Option<Launcher> {
        Some(match s {
            "proot" => Launcher::Proot,
            "chroot" => Launcher::Chroot,
            "direct" => Launcher::Direct,
            _ => return None,
        })
    }

    /// Runs as the app's uid and shows the guest its tree by rewriting paths, binds included: what
    /// proot and the direct launcher share, and the chroot launcher does not.
    pub fn rewrites_paths(self) -> bool {
        matches!(self, Launcher::Proot | Launcher::Direct)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bind {
    pub host: String,
    pub guest: String,
}

/// A filesystem to mount under the rootfs (`fstype`) or a host path to bind recursively (`bind`).
/// `options` is fstab style: `ro,nosuid,nodev,noexec` become mount flags, the rest is fs data.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Mount {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fstype: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bind: Option<String>,
    pub guest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<String>,
    /// Failure is a warning, not an error.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
}

/// A symlink created at `guest` (after the mounts) pointing at `target`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Symlink {
    pub target: String,
    pub guest: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum LauncherSpec {
    Proot {
        requires_root: bool,
        /// The deployment contains link2symlink chains; proot must run with --link2symlink.
        link2symlink: bool,
    },
    Chroot {
        requires_root: bool,
        /// `mount` is required; the others are best-effort (Android kernels may lack some).
        namespaces: Vec<String>,
        /// Mounted inside the new mount namespace before the binds; guest paths are in `rootfs`.
        mounts: Vec<Mount>,
        symlinks: Vec<Symlink>,
        warnings: Vec<String>,
    },
    Direct {
        requires_root: bool,
        /// The deployment contains link2symlink chains; the launcher must run with --link2symlink.
        link2symlink: bool,
        /// Guest path the launcher preloads its hook from (`--hook`); Selkie binds the library there.
        hook: String,
        /// Guest files that `binds` covers with patched copies (see `direct.rs`).
        patched: Vec<String>,
        warnings: Vec<String>,
    },
}

/// What `supervise --systemd` needs on top of the deployment's binds.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SystemdSpec {
    /// Bound after `/sys`: the writable cgroup stand-in.
    pub binds: Vec<Bind>,
    /// Where the LD_PRELOAD cgroup shim (built for the guest's glibc) is placed in the guest.
    pub shim: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ShellSpec {
    pub rootfs: String,
    pub binds: Vec<Bind>,
    pub systemd: SystemdSpec,
    pub env: BTreeMap<String, String>,
    pub cwd: String,
    pub session_label: Option<String>,
    /// The graphical session started by default (see `session::describe`).
    pub session: Value,
    /// Every session the deployment offers (see `session::Entry::to_json`).
    pub sessions: Vec<Value>,
    pub launcher: LauncherSpec,
    /// Guest paths the launcher binds its guest droidc over (as it binds `/usr/bin/droidc`): the
    /// `sudo`/`su`/`pkexec` shims, which ask the host spawner for a root command, and `bwrap`, which asks it for a sandbox. Only under proot and the direct launcher;
    /// chroot has a real root path, and binding over a setuid binary there would disable the real thing.
    pub shims: Vec<String>,
}

fn fs_mount(fstype: &str, guest: &str, options: &str) -> Mount {
    Mount {
        fstype: Some(fstype.into()),
        bind: None,
        guest: guest.into(),
        options: Some(options.into()),
        optional: false,
    }
}

fn bind_mount(host: &str) -> Mount {
    Mount {
        fstype: None,
        bind: Some(host.into()),
        guest: host.into(),
        options: None,
        optional: false,
    }
}

/// A private `/dev` (tmpfs) with only the harmless host nodes: the guest never sees Android's
/// block devices or binder. Selkie adds GPU, input, fuse and tun nodes with `--bind`.
pub fn chroot_mounts() -> Vec<Mount> {
    let mut m = vec![
        fs_mount("proc", "/proc", "nosuid,nodev,noexec"),
        fs_mount("sysfs", "/sys", "ro,nosuid,nodev,noexec"),
        // Only mounted inside a cgroup namespace, never Android's whole tree.
        Mount {
            optional: true,
            ..fs_mount("cgroup2", "/sys/fs/cgroup", "nosuid,nodev,noexec")
        },
        fs_mount("tmpfs", "/dev", "nosuid,mode=0755"),
    ];
    m.extend(
        ["null", "zero", "full", "random", "urandom", "tty"]
            .map(|n| bind_mount(&format!("/dev/{n}"))),
    );
    m.extend([
        fs_mount(
            "devpts",
            "/dev/pts",
            "nosuid,noexec,newinstance,ptmxmode=0666,mode=0620",
        ),
        fs_mount("tmpfs", "/dev/shm", "nosuid,nodev,mode=1777"),
        fs_mount("tmpfs", "/run", "nosuid,nodev,mode=0755"),
        fs_mount("tmpfs", "/tmp", "nosuid,nodev,mode=1777"),
    ]);
    m
}

pub fn chroot_symlinks() -> Vec<Symlink> {
    [
        ("pts/ptmx", "/dev/ptmx"),
        ("/proc/self/fd", "/dev/fd"),
        ("/proc/self/fd/0", "/dev/stdin"),
        ("/proc/self/fd/1", "/dev/stdout"),
        ("/proc/self/fd/2", "/dev/stderr"),
    ]
    .map(|(t, g)| Symlink {
        target: t.into(),
        guest: g.into(),
    })
    .to_vec()
}

pub fn shell_spec(root: &Root, launcher: Launcher) -> Result<ShellSpec> {
    let extra_font = std::env::var_os("DROIDC_ANDROID_FONT").map(std::path::PathBuf::from);
    shell_spec_with_fonts(
        root,
        launcher,
        Path::new("/system/fonts"),
        extra_font.as_deref(),
        rustix::process::geteuid().is_root(),
    )
}

/// Where the guest finds droidc's state.
pub const GUEST_ROOT: &str = "/run/droidc/root";

/// What `seal` hides from the default container, which lives in the root itself: the other
/// containers, the blob store, the trust policy and the notes of pulled images.
const SEALED_DIRS: [&str; 3] = ["containers", "blobs", "pulled"];
const SEALED_FILES: [&str; 1] = ["policy.json"];

/// Narrows a spec's view of droidc's state to this container's own (#107). By default the whole
/// root is bound at [`GUEST_ROOT`], so a guest can read and change every container, the blob store
/// and the trust policy. Sealed, a named container gets only its own directory, at the place under
/// [`GUEST_ROOT`] where the guest's droidc looks for it; the default container, whose state is the
/// root's top level, keeps the root with an empty directory or file bound over everything that is
/// not its own.
///
/// What this is not: a boundary under proot. The guest runs as the same uid as the engine and
/// proot only rewrites paths, so this keeps honest programs and stray writes out, not a program
/// that sets out to escape. The chroot launcher with link2symlink still binds the whole root at
/// its host path, which sealing leaves alone because the deployment's links need it.
pub fn seal(root: &Root, mut spec: ShellSpec) -> Result<ShellSpec> {
    let Some(at) = spec.binds.iter().position(|b| b.guest == GUEST_ROOT) else {
        return Ok(spec);
    };
    let abs = |p: &Path| -> String {
        std::path::absolute(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .display()
            .to_string()
    };
    if !root.is_default() {
        spec.binds[at] = Bind {
            host: abs(&root.cdir).trim_end_matches('/').to_string(),
            guest: format!("{GUEST_ROOT}/containers/{}", root.container),
        };
        return Ok(spec);
    }
    let sealed = root.cdir.join("sealed");
    let empty_dir = sealed.join("empty");
    let empty_file = sealed.join("none");
    fs::create_dir_all(&empty_dir).context(empty_dir.display())?;
    if !empty_file.is_file() {
        fs::write(&empty_file, b"").context(empty_file.display())?;
    }
    // Only over what exists: the chroot launcher would create a missing target inside the root.
    for name in SEALED_DIRS {
        if root.path.join(name).is_dir() {
            spec.binds.push(Bind {
                host: abs(&empty_dir),
                guest: format!("{GUEST_ROOT}/{name}"),
            });
        }
    }
    for name in SEALED_FILES {
        if root.path.join(name).is_file() {
            spec.binds.push(Bind {
                host: abs(&empty_file),
                guest: format!("{GUEST_ROOT}/{name}"),
            });
        }
    }
    Ok(spec)
}

pub(crate) fn shell_spec_with_fonts(
    root: &Root,
    launcher: Launcher,
    system_fonts: &Path,
    extra_font: Option<&Path>,
    real_root: bool,
) -> Result<ShellSpec> {
    let root_path = root.path.as_path();
    let cur = root
        .current_id()
        .ok_or_else(|| Error::not_found("no current deployment"))?;
    let record = root.read_record(&cur)?;
    let catalog = crate::session::catalog(root)?;
    let abs = std::path::absolute(root_path).unwrap_or_else(|_| root_path.to_path_buf());
    let r = abs.display().to_string();
    // This container's state directory, absolute like `r`.
    let c = abs.join(root.cdir.strip_prefix(&root.path).unwrap_or(Path::new("")));
    let c = c.display().to_string().trim_end_matches('/').to_string();
    let mut rootfs = format!("{c}/current/rootfs");
    let link2symlink = record.stats.link_strategy_used.contains("link2symlink");
    let bind = |host: String, guest: &str| Bind {
        host,
        guest: guest.into(),
    };
    let mut binds = vec![
        bind(format!("{c}/var"), "/var"),
        bind(format!("{c}/home"), "/home"),
        bind(r.clone(), GUEST_ROOT),
    ];
    let mut phoc_warning = None;
    if catalog.sessions.iter().any(|entry| entry.nested_phosh()) {
        let guest = crate::apps::GuestFs::for_root(root)?;
        // Always prepared: it is droidc's own file, under the container's state, so a session that
        // starts phoc itself can name it (`-C`) even where there is nothing to bind it over.
        let file = crate::phoc::prepare(root, &guest)?;
        let is_file = |name: &str| {
            guest
                .host(Path::new(name))
                .is_some_and(|p| fs::metadata(p).is_ok_and(|m| m.is_file()))
        };
        // phosh-session passes phoc `/etc/phosh/phoc.ini`, else the image's own copy. The chroot
        // launcher would create a missing bind target inside the deployment, so it binds over
        // whichever of them exists; proot can bind a missing destination.
        let target = if launcher == Launcher::Chroot && !is_file(crate::phoc::TARGET) {
            is_file(crate::phoc::DEFAULT).then_some(crate::phoc::DEFAULT)
        } else {
            Some(crate::phoc::TARGET)
        };
        match target {
            Some(target) => {
                let file = std::path::absolute(file).context("absolute Phosh config path")?;
                binds.push(bind(file.display().to_string(), target));
            }
            None => {
                phoc_warning = Some(
                    "nested Phosh config bind skipped: the deployment has no /etc/phosh/phoc.ini or /usr/share/phosh/phoc.ini"
                        .to_string(),
                );
            }
        }
    }
    // The guest droidc lives at a host path only the launcher knows (Selkie's libdroidc-guest.so), so
    // the shims are listed for it to bind rather than bound here.
    let shims = if launcher.rewrites_paths() {
        crate::spawn::SHIMS
            .iter()
            .chain([&crate::open::SHIM])
            .map(|s| s.to_string())
            .collect()
    } else {
        Vec::new()
    };
    let launcher_kind = launcher;
    let launcher = match launcher {
        Launcher::Proot => LauncherSpec::Proot {
            requires_root: false,
            link2symlink,
        },
        Launcher::Direct => {
            let guest = crate::apps::GuestFs::for_root(root)?;
            let prepared = crate::direct::prepare(root, &guest, &cur);
            let mut warnings = prepared.warnings;
            warnings.extend(phoc_warning);
            let patched = prepared.binds.iter().map(|b| b.guest.clone()).collect();
            binds.extend(prepared.binds);
            LauncherSpec::Direct {
                requires_root: false,
                link2symlink,
                hook: crate::direct::HOOK_GUEST.into(),
                patched,
                warnings,
            }
        }
        Launcher::Chroot => {
            let mut warnings = Vec::new();
            warnings.extend(phoc_warning);
            if link2symlink {
                // The chains are absolute symlinks to `<canonical root>/...` on the host. Binding
                // the root at that same path inside the guest makes them resolve without proot
                // (they still look like symlinks to lstat, not hard links).
                let canon = fs::canonicalize(root_path).context(root_path.display())?;
                let c = canon.display().to_string();
                binds.push(bind(c.clone(), &c));
                warnings.push("deployment uses link2symlink; redeploy with --links hardlink as root for real hard links".into());
            }
            if record.ownership.as_deref() != Some(crate::record::OWNERSHIP_IMAGE) {
                warnings.push("ownership not applied (run `droidc fix-ownership` as root): setuid binaries (sudo, su, pkexec) and ownership checks (sshd, polkit) will fail".into());
            }
            LauncherSpec::Chroot {
                requires_root: true,
                namespaces: ["mount", "pid", "uts", "ipc", "cgroup"]
                    .map(String::from)
                    .to_vec(),
                mounts: chroot_mounts(),
                symlinks: chroot_symlinks(),
                warnings,
            }
        }
    };
    let mut env: BTreeMap<String, String> = [
        ("DROIDC_ROOT", "/run/droidc/root"),
        ("DROIDC_CONTAINER", root.container.as_str()),
        ("HOME", "/root"),
        ("PATH", DEFAULT_PATH),
        ("TERM", "xterm-256color"),
        ("LANG", "C.UTF-8"),
    ]
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .into();
    match crate::fonts::prepare(
        &record,
        launcher_kind,
        system_fonts,
        extra_font,
        &Path::new(&c).join("fontconfig"),
        real_root,
    ) {
        Ok(Some((font_binds, config))) => {
            rootfs = format!("{c}/deployments/{cur}/rootfs");
            binds.extend(font_binds);
            env.insert("FONTCONFIG_FILE".into(), config);
        }
        Ok(None) => {}
        Err(e) => eprintln!("warn: Android font bridge unavailable: {e}"),
    }
    Ok(ShellSpec {
        rootfs,
        binds,
        // Only for `supervise --systemd`: the cgroup stand-in must be bound after `/sys`, and the
        // LD_PRELOAD library (built for the guest's glibc) placed at `shim`.
        systemd: SystemdSpec {
            binds: vec![bind(format!("{c}/cgroup"), "/sys/fs/cgroup")],
            shim: "/usr/lib/droidc/cgshim.so".into(),
        },
        env,
        cwd: "/root".into(),
        session: crate::session::describe(catalog.default_entry(), record.session_label.as_deref()),
        sessions: catalog
            .sessions
            .iter()
            .map(crate::session::Entry::to_json)
            .collect(),
        session_label: record.session_label,
        launcher,
        shims,
    })
}
