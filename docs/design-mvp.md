# droidc MVP design and contracts

This is the contract between droidc (Rust engine) and Selkie (Android app), and between the parts
of droidc. Read `droiddeck-runtime-internals.md` first for background.

## Build targets

- droidc is built as a **fully static musl binary**: `x86_64-unknown-linux-musl` and
  `aarch64-unknown-linux-musl`. The same binary runs on a Linux host, on Android (shipped as
  `jniLibs/<abi>/libdroidc.so`, exec'd from `nativeLibraryDir`) and *inside* the guest under proot
  (bound to `/usr/bin/droidc`), so `droidc status --json` works in the in-app terminal and the
  session supervisor can be the same binary.
  - How Selkie gets these binaries as a signed OCI artifact instead of building them, and how it
    updates them, is in [design/engine-artifact.md](design/engine-artifact.md).
  - No NDK is needed for droidc. Android has no `/etc/resolv.conf` and no system CA store usable by
    musl, so networking uses **rustls + webpki-roots** and a resolver that takes nameservers from
    `--dns`/`DROIDC_DNS` (comma-separated IPs; Selkie passes Android's current DNS servers),
    falling back to `/etc/resolv.conf`, then `1.1.1.1,8.8.8.8`.
- Extra CA bundle for development/proxies: `DROIDC_EXTRA_CA_FILE` (then `SSL_CERT_FILE`) adds PEM
  certificates on top of webpki-roots. `HTTPS_PROXY`/`NO_PROXY` are honored.
- proot is built separately with the NDK (bionic), GPL-2, see Selkie `third_party/proot/`.

## Platform

Platform comes from `uname(2)` `machine`, never from Android's ABI list:
`aarch64`→`arm64`, `x86_64`→`amd64`, and `armv7l` or `armv8l` (what a 32-bit program is told on a
64-bit ARM kernel, as on a Wear OS watch)→`arm`, for which an image's `linux/arm/v7` entry is taken.
`--platform linux/arm64` overrides (used to unpack an arm64
image on an x86_64 host for measurement only).

## On-disk layout (`--root`, env `DROIDC_ROOT`, default `$XDG_DATA_HOME/droidc`)

```
<root>/
  policy.json                 trust policy (written with defaults on first run if absent)
  blobs/sha256/<hex>          content-addressed blobs (manifests, configs, layers); GC'd
  deployments/<id>/           id = first 16 hex chars of the image manifest digest
    deployment.json           metadata, see "Deployment record"
    metadata.jsonl.zst        per-path uid, gid, mode, setuid/setgid/sticky, xattrs, link info
    usr-etc-modes.json        /usr/etc modes as unpacked, recorded before /usr is sealed
    rootfs/                   the guest root; never written after it is deployed
      usr/etc/                pristine /etc from the image (ostree style)
      etc/                    merged /etc (3-way merge result)
      var -> (empty dir; persistent var is bound over it)
  current  -> deployments/<id>   relative symlink, replaced atomically (symlink + rename)
  previous -> deployments/<id>   exactly one previous
  staging/<id>/               in-progress unpack; deleted on success or on recovery
  staging/PENDING             marker JSON {op, id, started}; present only during an operation
  var/                        persistent /var for every deployment (bound to /var)
  home/                       persistent /home (bound to /home); /root is bound to home/root
  cgroup/                     cgroup stand-in for `supervise --systemd` (bound to /sys/fs/cgroup)
  fontconfig/                 generated Android fontconfig files when the font bridge is active
  session.json                optional graphical session override (`droidc session set`)
  lock                        flock(2) lock; one mutating command at a time, for every container
  containers/<name>/          a named container: its own deployments/, current, previous,
                              staging/, var/, home/, cgroup/ and session.json, as above
```

### Containers

One root holds any number of containers, picked with `--container NAME` (env `DROIDC_CONTAINER`,
default `default`). Names are 1-63 of `a-z 0-9 - _ .`, starting with a letter or digit. The
`default` container is the top of the root, exactly the layout above, so roots made before
containers keep working without a migration. Every other container keeps the per-container entries
under `containers/<name>/`.

Shared by all containers: `blobs/` (an image is downloaded once, whichever container pulls it
first), `policy.json` and `lock`. Each container has its own deployments, so two containers on one
image each unpack it and each keep their own `/etc` merge, `/var`, `/home` and session. Sharing
unpacked deployments between containers is a later step: it needs a read-only `/usr` and a
per-container `/etc` first.

GC is per container for deployments, but blob GC keeps every blob that any container's `current`
or `previous` deployment needs. `container rm NAME` deletes `containers/NAME/` and then GCs the
blobs nothing else uses. `container rm default` deletes only the default container's own entries at the
top of the root (deployments, `current`, `previous`, `staging/`, `var/`, `home/`, `cgroup/`,
`phoc/`, `fontconfig/`, `session.json`); the blobs, policy and other containers stay.

`shell-spec` for a named container binds that container's `var/`, `home/` and `cgroup/`, still binds
the whole root at `/run/droidc/root`, and sets `DROIDC_CONTAINER` beside `DROIDC_ROOT`, so `droidc`
inside the guest (`status`, `session`, `supervise --session`) reads the same container.

Crash safety: write `staging/PENDING`, unpack into `staging/<id>`, fsync, rename into
`deployments/<id>`, then update `previous` and `current` with symlink-to-temp + `rename(2)`, then
remove `PENDING`. Any command that finds `PENDING` first recovers: deletes `staging/*`, and if
`deployments/<id>` exists but `current` doesn't point at it, leaves it for GC. GC removes
deployments other than current/previous and blobs not referenced by them.

**Deviation (implemented):** recovery is *roll-forward* once the deployment is complete. `PENDING`
is `{op: switch|rollback, id, prev, started}` where `id` becomes `current` and `prev` (the old
`current`) becomes `previous`. If `deployments/<id>/deployment.json` exists (the staging directory was
already renamed in), recovery finishes the swaps (idempotent: seed `var/`, `previous` := `prev`,
`current` := `id`). Only when the deployment is not yet in place does it discard `staging/*`. This
avoids ending up with `previous == current` after a crash between the two symlink renames and makes
`rollback` restartable. A successful `switch`/`upgrade` runs GC at the end (phase `gc`).

## Unpacking

- Layers are applied in order (gzip, zstd, uncompressed tar). OCI whiteouts: `.wh.<name>` deletes,
  `.wh..wh..opq` makes the directory opaque.
- Dropped: `/boot`, `/usr/lib/modules`, `/usr/lib/firmware`, `/usr/lib/ostree-boot`, kernel and UKI
  files (`vmlinuz*`, `initramfs*`, `*.efi` under `/usr/lib/systemd/boot` and `/boot`).
- No chown. Mode bits that are safe (rwx, and the sticky bit on directories) are applied;
  uid/gid/setuid/setgid/xattrs go to `metadata.jsonl.zst`. Directories are made owner-writable
  (`mode & 0o1777 | 0o700`) so the tree can be updated and deleted; a `1777` `/tmp` or `/var/tmp`
  stays `1777`.
  Judgment call: regular files additionally get owner read+write (`mode | 0o600`) because the app uid
  must be able to read/replace everything (e.g. a `000` `/etc/shadow`); the true mode is in the
  metadata. Mtimes of regular files are kept; special files (devices, fifos) are skipped.
- `/usr` is read-only, as on a bootc host: every switch and rollback (after the `/etc` merge and
  `/var` seed), and `fix-ownership --undo`, clear the write bits throughout the deployment's `/usr`,
  `/usr/etc` included; directories keep their read and search bits. Permission bits are all a
  non-root app uid has, so a guest `pip install`, `npm -g` or `make install` into `/usr` fails with
  EACCES instead of changing a verified image it would lose on the next upgrade. It is not a
  security boundary: the app uid owns the files and can chmod them back. It only holds for
  non-root guests (proot `-i uid:gid`, Selkie's default): root ignores the bits, and so does proot's
  fake root (`-0`, Selkie's root mode, checked with upstream proot 5.1), as well as the chroot
  launcher. Image-owned deployments (`fix-ownership`) keep their image modes and are not sealed.
  Symlinks are never followed. Files hard-linked from outside `/usr` (found through the `h` rows of
  `metadata.jsonl.zst`, such as a seeded `/var` file) keep their write bits, so the other name
  stays writable. Sealing is best effort: an entry that cannot be changed is a warning,
  not a failed switch. gc and re-deploying an id delete the tree with `rmtree`, which makes each
  directory writable again first; apart from `fix-ownership` (root), no other droidc step writes
  into a deployed `rootfs/usr`.
  - Before sealing, droidc records `/usr/etc`'s modes (as the merge reads them, owner write bit
    included) in `usr-etc-modes.json`, unless it is already there. The next `/etc` merge reads the
    old pristine modes from it, so sealed files do not look locally changed. A deployment unpacked
    by an older droidc is recorded when it is next sealed. Without a readable record, the merge
    restores only the owner write bit, so a group- or other-writable `/etc` file is then kept as
    a local change. The image's modes stay in `metadata.jsonl.zst`.
- `metadata.jsonl.zst`: one JSON object per final path (sorted), `{"p","t","u","g","m","x","l"}`:
  type `f|d|l|h`, uid, gid, full mode incl. setuid/setgid/sticky, xattrs (name -> base64 value, from
  PAX `SCHILY.xattr.*`), symlink/hard-link target. Paths are as in the final rootfs (image `etc/`
  appears as `usr/etc/`). The directories `/boot`, `/usr/lib/modules`, ... are kept but empty.
- `/etc` from the image is moved to `usr/etc` after the last layer.
- Hard links go through `trait LinkStrategy`: `hardlink`, `link2symlink` (proot-compatible layout,
  so `proot --link2symlink` sees real hard links), `copy`, and `auto` (try `link(2)`, on
  EPERM/EACCES/EXDEV fall back to link2symlink). Selkie passes `--links link2symlink` on Android.
  - `link2symlink` creates exactly the structure proot's extension creates (format below), with
    absolute host paths that point at the **final** location (`<root>/deployments/<id>/rootfs/...`,
    `etc/` mapped to `usr/etc/`, seeded `var/` mapped to `<root>/var/`). `<root>` is canonicalized
    when droidc opens it, so Selkie must run proot on that same canonical path and must not move or
    rename the root afterwards (existing chains would dangle). Prefix: `.l2s.` (Termux proot,
    default); upstream proot-me uses `.proot.l2s.` - set `DROIDC_L2S_PREFIX` to match the proot in use.
  - Hard links whose target is later replaced or whited out in a later layer keep working (the
    unpacker never writes through an existing inode and maintains l2s link counts on removal).

### link2symlink on-disk format

For a regular file `D/name` that gets a second name `E/other`:

```
D/.l2s.name0001.0002   regular file, the real data ("final"); suffix = link count, >= 4 digits
D/.l2s.name0001        symlink -> <abs path of D/.l2s.name0001.0002>               ("intermediate")
D/name                 symlink -> <abs path of D/.l2s.name0001>
E/other                symlink -> <abs path of D/.l2s.name0001>
```

`0001` is the first free 4-digit suffix (1..9999) for that name in `D`. Another link renames the
final file to `...0003` and re-creates the intermediate; removing a name reverses this and deletes
intermediate and final at zero. Names too long for the suffixes (ENAMETOOLONG) or full chains
(EMLINK) fall back to a copy. See `crates/droidc/src/link.rs`.
- Recorded in `deployment.json`: hard-link count, strategy used, file count, bytes on disk, unpack
  seconds, download bytes.
- Before unpacking, check free space (`statvfs`) against an estimate (2.5x compressed size, plus
  compressed size if blobs are not yet cached); fail with error kind `storage`.

## /etc 3-way merge (on deploy)

Inputs: old pristine (`current/rootfs/usr/etc`), old live (`current/rootfs/etc`), new pristine.
For each path: unchanged locally (old live == old pristine) → take new pristine; modified or added
locally → keep local; deleted locally → stays deleted. First deployment: live = copy of pristine.
The old pristine tree is sealed (see Unpacking), so its modes come from the old deployment's
`usr-etc-modes.json`.

After the merge, when the host's real user-namespace probe fails, droidc adds
`/etc/profile.d/droidc-containers.sh` to the **live** tree only. Interactive shells explain why
podman, toolbox and distrobox cannot run and point to skopeo for pulling and inspecting images.
The pristine `usr/etc` is untouched; local replacements and deleted profile directories are
preserved (symlinked/non-directory `profile.d` is left alone). A subsequent deployment on
a host with user namespaces removes only the unchanged droidc notice.

## Signatures and trust policy

`policy.json` (droidc format, inspired by containers-policy.json):

```json
{
  "version": 1,
  "default": "reject",
  "images": [
    {"match": "ghcr.io/projectbluefin/bluefin-lts",
     "keyless": {"issuer": "https://token.actions.githubusercontent.com",
                 "subject_regex": "^https://github\\.com/projectbluefin/"}},
    {"match": "ghcr.io/ublue-os/*", "keys": ["-----BEGIN PUBLIC KEY-----..."]},
    {"match": "ghcr.io/pinniped-os/*", "keys": ["-----BEGIN PUBLIC KEY-----..."]},
    {"match": "quay.io/pocketblue/*", "keys": ["-----BEGIN PUBLIC KEY-----..."]},
    {"match": "ghcr.io/droidc-dev/droidc-engine",
     "keyless": {"issuer": "https://token.actions.githubusercontent.com",
                 "subject": "https://github.com/droidc-dev/droidc/.github/workflows/release.yml@refs/heads/main"}}
  ]
}
```

- Signatures are found as cosign "simple signing" tags `sha256-<hex>.sig` on the per-platform
  manifest digest (falling back to the index digest). Bluefin LTS is signed **keyless**
  (Fulcio cert + Rekor bundle in layer annotations), not with `cosign.pub`.
- Keyless verification is offline: Sigstore public-good trusted root embedded in the binary
  (overridable), leaf cert chain to Fulcio, Rekor SET verified, cert valid at the integrated time,
  issuer and SAN checked against policy, payload `critical.image.docker-manifest-digest` equals the
  pulled digest.
- An image with no matching policy entry, or no signature, fails with error kind `signature` unless
  `--insecure-allow-unsigned` is given; the deployment then records `"insecure": true` and status
  shows it.

## CLI

```
droidc [--root DIR] [--container NAME] [--json] [--dns IPS] <command>
  version                       engine version and host-link protocol version
  artifact pull <ref> --dest DIR [--platform android/arch]  fetch and verify an engine artifact
  switch <ref> [--insecure-allow-unsigned] [--platform os/arch] [--links auto|hardlink|link2symlink|copy]
         [--apply-ownership]    (root) fix-ownership the deployment it activates
  upgrade                       re-pull current ref; no-op if digest unchanged
  rollback                      swap current and previous
  status                        current, previous, staged
  doctor                        check the current process's guest preload configuration
  gc [--pulled] [--drop-previous] [--dry-run]
  shell-spec [--launcher proot|chroot|direct]  how to enter the current deployment (rootfs, binds, env, cwd)
  platform                      detected platform and probed host capabilities
  enter [--bind H:G] [--env K=V] [--hostname N] -- <cmd...>   (as root) run cmd in the deployment
  fix-ownership [--undo]        (as root) apply image uid/gid/mode/xattrs; --undo: back to the app uid
  supervise -- <cmd...>         (inside the guest) start session services, dbus first, then cmd
  supervise --session [--session-id ID] [--width W --height H --scale S] [-- cmd...]
                                (inside the guest) start a graphical session, see "Graphical session"
  bridge [--width W --height H --scale S --connector C --dump-frame PNG]
                                (inside the guest) show a headless session compositor on the host compositor
  session [show|list|set|clear] the graphical sessions (see "Graphical session"); bare `session` shows
  container list                every container with its current and previous deployment
  container rm <name>           delete a container (default: only its own state), then GC blobs nothing else uses
```

### `--json` output: newline-delimited JSON on stdout

Every line is one object with an `event` field. Human text goes to stderr.

```json
{"event":"progress","phase":"resolve|download|verify|unpack|etc-merge|deploy|ownership|gc","current":123,"total":456,"unit":"bytes|files|layers","message":"layer 3/68"}
{"event":"log","level":"info|warn|error","message":"..."}
{"event":"result","ok":true,"data":{...}}
{"event":"result","ok":false,"error":{"kind":"network|signature|storage|not-found|invalid|locked|internal","message":"..."}}
```

The last line is always a `result`. Exit status is 0 iff `ok`.

### Deployment record (`deployment.json`, and each entry of `status`)

```json
{"id":"d2a12ef344f80bb0","image_ref":"ghcr.io/projectbluefin/bluefin-lts:stable",
 "manifest_digest":"sha256:...","index_digest":"sha256:...|null","config_digest":"sha256:...",
 "platform":"linux/arm64","created":"<image created>","deployed_at":"<rfc3339>",
 "session_label":"gnome|null","labels":{},
 "signature":{"verified":true,"mode":"keyless|key|none","subject":"...","issuer":"...","policy_match":"..."},
 "insecure":false,
 "stats":{"download_bytes":0,"files":0,"bytes_on_disk":0,"hardlinks":0,"link_strategy":"link2symlink","unpack_seconds":0.0}}
```

`--version` prints `droidc 0.1.0 (9cf69ff)`: the git revision droidc was built from, with `-dirty` for
uncommitted changes (`build.rs`; set `DROIDC_GIT_REV` to build without a git checkout).

`platform` data: `{"os":"linux","arch":"arm64","user_namespaces":false}` (architecture varies).
The capability is probed with `unshare(CLONE_NEWUSER)` in an isolated child. Failure to launch,
syscall rejection, or a seccomp-killed child returns `false`; `true` does not guarantee that nested
containers work under proot or that other required kernel features exist.

`version` data: `{"version":"0.1.0 (9cf69ff)", "git_rev":"9cf69ff"|null,
"host_link_protocol":1, "features":["enter-seal","enter-join","gamepad","openxr","gc-plan","launcher-direct"]}`. The protocol is bumped on breaking changes to
CLI output or NDJSON events that Selkie parses. `features` names what this engine can do that an
older one with the same protocol could not, so Selkie asks for it only where it exists:
`enter-seal` is [`enter --seal`](#enter---seal) and `seal-check`, `enter-join` is
[`enter --join`](#enter---join). `gamepad` and
`openxr` are those bridges, and `gc-plan` is `gc --dry-run` and `gc --drop-previous`. An engine
without the list has none. Plain
`version` prints the same data as a JSON object.

`artifact pull` result data is the selected manifest's annotations as a JSON object mapping names
to strings; plain output prints the same object. The default platform is `android/<host arch>`.
`--dest` must not exist; the verified files are installed there atomically. Downloads are cached
and resumable under the shared root.

`host-link` writes `{"kind":"ready","version":"0.1.0 (9cf69ff)","protocol":1}` as its first
guest-to-host line; `protocol` is the same host-link protocol version.

`status` data: `{"version":"0.1.0 (9cf69ff)", "git_rev":"9cf69ff"|null, "root":..., "container":"default", "platform":{...}, "current":<record>|null, "previous":<record>|null,
"staged":<PENDING>|null}` (`staged` is non-null only while an operation runs or was interrupted).

`switch`/`upgrade` result data: `{"changed":true,"id","previous","deployment":<record>,"gc":{...}}`, or
`{"changed":false,"id","manifest_digest","deployment"}` when the digest is already current.
`switch --verify-only` resolves and verifies the signature (manifests and cosign `.sig` only, no
layers) and returns `{"changed":false,"verify_only":true,"id","manifest_digest","signature",...}`.
`pull <ref>` downloads an image and checks its signature without unpacking it or changing any
container, so a later `switch` to it fetches nothing; the signature is always required. It notes the
image in `<root>/pulled/<manifest digest>.json`, which keeps its blobs through `gc`, and returns
`{"pulled":{"image_ref","manifest_digest","config_digest","index_digest"?,"platform","bytes","pulled_at","signature"},"download_bytes":n}`.
`rollback`: `{"changed":true,"current","previous"}`. `gc`: `{"deployments_removed":[...],
"blobs_removed":n,"bytes_freed":n}`; `gc --pulled` forgets every pulled image first and adds
`"pulled_forgotten":n`. `gc --drop-previous` forgets the version the container could `rollback` to and
adds `"previous_dropped":id`. With `--dry-run` nothing is removed: the answer says what would go and
how much that frees, with `"dry_run":true`. `stats` additionally has `link_strategy_used`.
`container list`: `{"containers":[{"name","current":{"id","image_ref"}|null,"previous":...|null}]}`
(`default` is listed only when it has a deployment). `container rm`: `{"removed","bytes_freed","gc":{...}}`.

### `shell-spec` data

```json
{"rootfs":"<root>/current/rootfs","binds":[{"host":"<root>/var","guest":"/var"},{"host":"<root>/home","guest":"/home"},{"host":"<root>","guest":"/run/droidc/root"}],
 "systemd":{"binds":[{"host":"<root>/cgroup","guest":"/sys/fs/cgroup"}],"shim":"/usr/lib/droidc/cgshim.so"},
 "env":{"DROIDC_ROOT":"/run/droidc/root","HOME":"/root","PATH":"...","TERM":"xterm-256color","LANG":"C.UTF-8"},
 "cwd":"/root","session_label":"gnome",
 "session":{"id":"label","name":"GNOME","renderer":"screencast","exec":["gnome-shell","--headless"],
            "services":[["pipewire"],["wireplumber"]],"configured":true,"source":"label|override|xdg"},
 "sessions":[{"id":"label",...},{"id":"sm.puri.Phosh","source":"xdg",...}],
 "launcher":{"kind":"proot","requires_root":false,"link2symlink":true}}
```

`session` is the session `supervise --session` starts when none is named; `session.configured` is
false (and `id`/`renderer`/`exec` null) when nothing runnable describes one. `sessions` is every
session, as `droidc session list` gives them (see "Graphical session").

Selkie adds Android binds (`/dev`, `/proc`, `/sys`, fake proc files, `/usr/bin/droidc` → the
`libdroidc.so` path) and runs `proot` (with `--link2symlink` when `launcher.link2symlink`).

For a non-root proot launch, if `/system/fonts` is readable and the current deployment has
`signature.verified == true` and `insecure == false`, `shell-spec` adds the Android fonts at
`/run/droidc/android-fonts` and sets `FONTCONFIG_FILE` to a generated configuration. It includes
the image's `/etc/fonts/fonts.conf` first, then a droidc `conf.d` snippet adding Android fonts and
Noto Color Emoji as a fallback. Fontconfig still chooses fonts according to its normal matching
rules. The returned `rootfs` points to the checked deployment by ID rather than through `current`,
so a concurrent switch cannot give another image its font binds. The configuration is written
atomically under the container's `fontconfig/` state directory
when `shell-spec` runs, including for deployments made before this feature. If it cannot be
written, the normal shell spec is returned without the bridge.

The host may set `DROIDC_ANDROID_FONT` on the `shell-spec` process to the absolute path of one
additional font file, for example an updated emoji font obtained by Selkie from Android's
`SystemFonts.getAvailableFonts()` and `Font.getFile()`. An unset, missing, unreadable, writable,
app-owned, group-writable or world-writable file, or one under a directory writable by the app uid,
is ignored. The accepted file is bound under a
selection-specific `/run/droidc/fontconfig-<id>/fonts/updated.ttf`, ahead of the system font
directory; the selection-specific path prevents fontconfig caches from being shared between
different font files. Android does not
permit the app uid to enumerate `/data/fonts/files`, so droidc cannot discover updated fonts itself.
Selkie must provide the variable on each host `shell-spec` invocation; it is not passed to the guest.
Restart guest processes to pick up a newly selected file.

Flatpak apps do not get the bridge. A sandbox has no `/run/droidc`, and fontconfig given a
`FONTCONFIG_FILE` it cannot read loads no configuration at all, not even the runtime's own
`/etc/fonts`, so the `bwrap` shim drops a `FONTCONFIG_FILE` that names a generated
`/run/droidc/fontconfig-<id>/` path unless the sandbox binds it, whether it is inherited or comes as a
`--setenv`, which is how Flatpak passes on the session's environment.
The app then reads its runtime's fontconfig. Android's fonts and the updated emoji font are not
available to it: Flatpak does not expose paths under `/run`.

Proot has no read-only bind option; this bridge relies on Android's system-font mount and the
extra file's host permissions to prevent writes by the app uid. It is not enabled for real-root
invocations or `--launcher chroot`, where those permissions are insufficient. Android permissions
and SELinux can also make an otherwise present font unavailable.

`shell-spec --launcher direct` is for the direct launcher (`droidc-launch`, no proot; see
[`design/direct-launcher.md`](design/direct-launcher.md)). Everything is as for proot, fonts and
`shims` included, with patched copies of the guest's loader and libc appended to `binds`, and
`launcher` becomes
`{"kind":"direct","requires_root":false,"link2symlink":…,"hook":"/usr/lib/droidc/guesthook.so","patched":[guest paths],"warnings":[]}`.
Selkie binds its `libguesthook.so` at `hook` and passes the launcher proot's own options.

`shell-spec --launcher chroot` is for devices where Selkie has real root (Magisk, KernelSU, Shizuku
started as root). Selkie chooses; droidc runs as the app uid and cannot tell. `launcher` becomes:

```json
{"kind":"chroot","requires_root":true,"namespaces":["mount","pid","uts","ipc","cgroup"],
 "mounts":[{"fstype":"proc","guest":"/proc","options":"nosuid,nodev,noexec"},
           {"fstype":"sysfs","guest":"/sys","options":"ro,nosuid,nodev,noexec"},
           {"fstype":"cgroup2","guest":"/sys/fs/cgroup","options":"...","optional":true},
           {"fstype":"tmpfs","guest":"/dev","options":"nosuid,mode=0755"},
           {"bind":"/dev/null","guest":"/dev/null"}, ...zero, full, random, urandom, tty,
           {"fstype":"devpts","guest":"/dev/pts","options":"nosuid,noexec,newinstance,ptmxmode=0666,mode=0620"},
           {"fstype":"tmpfs","guest":"/dev/shm",...},{"fstype":"tmpfs","guest":"/run",...},{"fstype":"tmpfs","guest":"/tmp",...}],
 "symlinks":[{"target":"pts/ptmx","guest":"/dev/ptmx"},{"target":"/proc/self/fd","guest":"/dev/fd"}, ...stdin, stdout, stderr],
 "warnings":["..."]}
```

The launcher unshares `namespaces` (`mount` required, the rest best-effort), mounts `mounts`, creates
`symlinks`, binds `binds` under `rootfs`, chroots and execs. `options` are fstab style: `ro`,
`nosuid`, `nodev`, `noexec` are flags, the rest is filesystem data. `/dev` is a private tmpfs with
only harmless host nodes, so the guest never sees Android's block devices or binder; Selkie adds GPU,
input, fuse and tun nodes with `--bind`. cgroup2 is mounted only inside a cgroup namespace (the guest
sees its own subtree, never Android's whole tree), otherwise skipped. A link2symlink deployment gets
one more bind, the canonical `<root>` at the same path in the guest, so its absolute chains resolve
without proot. `warnings` flags a link2symlink deployment and a rootfs whose `/usr` is not owned by
uid 0 (ownership from `metadata.jsonl.zst` not applied), in which case setuid binaries and ownership
checks fail.

## Running droidc as root

Selkie creates `<root>` as the app before running anything through su. Every command that takes the
root lock, when run as root, hands back on exit (before releasing the lock) every entry under
`<root>` that belongs to uid 0 to the owner of `<root>`: the lock, `policy.json`, blobs, staging,
records, and deployments a root `switch` made without `--apply-ownership`, so non-root commands and
proot keep working. Left alone: the `rootfs` of image-owned deployments, and `var`/`home` while any
deployment is image-owned. Nothing happens when `<root>` itself belongs to root. Symlinks are never
followed. Each entry handed back also gets `<root>`'s SELinux label (`security.selinux`), as do the
entries `fix-ownership --undo` walks and the mount points `enter` creates (from their parent): on
Android a file a su process creates in app storage carries that process's MLS level instead of the
app's categories, and the app could read but not write, rename or delete it.

## `enter` (root launcher)

`droidc enter -- cmd...` is the `chroot` launcher above, done by droidc so Selkie only runs
`su -c '<libdroidc.so> --root <root> enter --bind <libdroidc-guest.so>:/usr/bin/droidc -- droidc supervise -- bash -l'`.
Not NDJSON: stdio belongs to the command; droidc's own errors go to stderr with exit 127, otherwise
the exit status is the command's (128+signal if it was killed).

1. Refuse unless euid is 0. Print the spec's `warnings` to stderr.
2. Canonicalize `rootfs` (pins `deployments/<id>` against a concurrent switch), add `--bind`/`--env`.
3. `unshare` the mount namespace (required), then pid, uts, ipc and cgroup one at a time, warning
   about each the kernel lacks (Android configs often have no SysV IPC). `--hostname` is dropped
   without a uts namespace (it would rename Android). Make `/` recursively private (nothing reaches
   Android's namespace), re-exec itself as the hidden `__enter-init <plan-json> -- cmd`, and wait.
4. `enter` first resets SIGTERM and SIGHUP to their default action (an inherited "ignore" from su
   or a wrapper would survive exec and keep the guest alive when Selkie stops a session). Init with
   a pid namespace: PID 1 with `PR_SET_PDEATHSIG(SIGKILL)`; when it exits or dies with `enter`, the
   kernel kills the whole namespace. Without one (the Android emulator's kernel has no pid or ipc
   namespace): a `PR_SET_CHILD_SUBREAPER` that reaps with a 50 ms `WNOHANG` poll and also watches its
   parent; when cmd exits or `enter` goes away (SIGTERM, SIGHUP, even SIGKILL) it SIGKILLs every
   remaining descendant and exits.
5. Mounts, symlinks, binds; hostname; `chroot`, `chdir(cwd)` (else `/`); run cmd with exactly the
   spec env; reap all children until cmd exits.

Every guest path is resolved with `openat2(RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS)` against the
rootfs and mounted through `/proc/self/fd/N`, so image symlinks (bootc's `/home -> var/home`, or a
hostile absolute or `..` one) can never put a mount on the host. Missing mount points are created
inside the rootfs (directories, or an empty file when the source is a file) and chowned to their
parent directory's owner, so the app-uid `gc` can still delete the deployment; a dangling symlink is
followed inside the rootfs and its target created. A failing `optional` mount is a warning.

Binds are made shallowest guest path first (stable, so of two on one path the later wins): a
`--bind DIR:/run` then lies under the deployment's own binds below `/run` instead of over them.

`DROIDC_ENTER_NO_NS=pid,ipc,...` skips those namespaces as if the kernel lacked them (testing).

### `enter --join`

Each `enter` makes a container of its own: its own `/run`, `/tmp` and processes. A session is
several commands that must share them (the session bus and its services, the link to Android, each
terminal), so all but the first are run with `droidc enter --join PID -- cmd...`, where PID is the
first `enter`'s process id, or a file that holds it (waited for up to 20 seconds, as is the
container behind it: whatever starts a container and what joins it are started together). It finds that `enter`'s init among its children, reads the plan from
its command line, and refuses unless the plan's rootfs is this container's current one (a process
id can be reused). It then joins each of the init's namespaces that isn't its own already (the
user namespace first, as its root, when the container is sealed), `chroot`s to the rootfs when the
container is not sealed (a sealed one's mount namespace has it as its root), and runs the command
with the plan's environment plus any `--env`. The command is killed when the joining process is,
and with the init where there is a pid namespace. `--bind`, `--hostname` and `--seal` belong to
the first `enter` and are refused here.

### `enter --seal`

Plain `enter` runs the guest as the machine's real root behind a chroot: guest root can mount over
Android, signal its processes and read every other container. `--seal` runs the guest in a user
namespace of its own instead, so its root is root only inside.

- **Ids.** Each container gets 131072 ids nothing else on the device uses, from 1073741824 up
  (above every id Android gives out), recorded as a slot number in `seal.json` in the container's
  directory and kept from then on. Guest ids 0 to 65535 are the first 65536 of them. If the store's
  owner (the app) has an id of 65536 or more (an app of a second Android user), that id is mapped
  to itself inside, on the one id after, so the files it owns still have an owner.
- **Files.** Nothing on disk is re-owned. Each tree the guest sees (the rootfs and every bind) is a
  detached copy of the mount (`open_tree(2)`) whose ids are mapped by the container's namespace
  (`mount_setattr(2)` with `MOUNT_ATTR_IDMAP`, Linux 5.12 on a filesystem that supports it), so
  on-disk id N is the guest's id N, and what the guest's root writes is root's on disk. A sealed
  container can still be entered unsealed, and the other way round. A bind whose filesystem can't
  be mapped is bound as it is, with a warning: its files belong to nobody inside. A rootfs that
  can't be mapped is an error.
- **Order.** Mapping a mount takes root over its filesystem, which the guest must not have. So
  `enter`, still real root, makes the namespace and every mapped tree, changes directory to the
  rootfs, and only then joins the namespace; the other namespaces are made after, so they belong
  to it. The init gets the trees as inherited file descriptors, attaches the rootfs on its working
  directory (which follows a process into a new mount namespace, where a descriptor opened before
  would still name the old one) and the binds on their mount points.
- **Leaving the host.** `pivot_root(2)` and a lazy unmount of the old root, not `chroot`: root in
  a user namespace may call `chroot` again and walk out of one.
- **What differs inside.** `/sys` is the host's, bound: a new sysfs takes owning the network
  namespace, which the container shares with Android. A pid namespace is required. The guest can't
  configure the network, load modules, or mount a filesystem that isn't allowed in a user
  namespace.

`droidc seal-check` (root) says whether all of that would work for the container's current
deployment, running nothing in it: `{"sealed": true, "base": N}`, or `{"sealed": false, "reason":
"..."}`. Selkie asks before it treats a root-mode container as sealed.

A device node bound from Android (a GPU's, say) keeps Android's owner, who is nobody inside: the
guest reaches it only if its mode lets everyone.

`DROIDC_SELF` gives the real droidc executable path for host-side re-exec. If `DROIDC_LAUNCHER`
is also set, droidc runs `<launcher> <self> <args>` (for example, `/system/bin/linker64` for a
[downloaded Android engine](design/engine-artifact.md#running-a-downloaded-engine-on-android)).
Without `DROIDC_SELF`, droidc uses `current_exe()` and ignores `DROIDC_LAUNCHER`. Neither variable
changes how droidc re-execs inside the guest.

Unverified on Android: the link2symlink self-bind assumes `<root>` canonicalizes to the same path in
su's mount namespace as in the app's when the chains were written (Magisk's namespace modes and
Android's app data isolation may differ). If not, the record needs the canonical root used at unpack.

## `fix-ownership` (root)

Applies `metadata.jsonl.zst` to the current deployment: uid/gid, then the full mode (setuid,
setgid, sticky; chown clears them), then xattrs (chown clears `security.capability`;
`security.selinux` is never applied). Rows map to trees: `usr/etc/X` also to the live `etc/X`;
`var/X` to `<root>/var/X` (only the deployment that seeded `<root>/var` has `var/` rows, unpack drops
them for the others). Every row is resolved with `openat2(O_PATH|O_NOFOLLOW, RESOLVE_IN_ROOT)` and
must match its recorded type, so neither the image nor a guest that ran as root (swapping a
directory for a symlink to a host path) can make it touch a host file. The exception: an `f`/`h`
row that link2symlink turned into a chain (an absolute link to an l2s-named intermediate) is followed
and accepted only if it ends at an l2s-named regular file inside the canonical root. Both layouts
(`.l2s.`, `.proot.l2s.`) are recognised whatever `DROIDC_L2S_PREFIX` says, because `sudo`/`su`
usually drop it. Any other symlink on an `h` row is a hard link to a symlink (ostree-built images
have thousands) and is left alone. `f`/`d`/`l` rows are applied first; an `h` row
only for an inode no `f` row reached (hard-link headers carry their own, often wrong, mode). The
record gets `"ownership":"image"`; result `{id, ownership, applied, via_l2s, xattr_errors,
skipped:{reason: n}}` (the `l2s chain does not resolve` count shows a canonical root mismatch).

From then on the root is root-only: every mutating command (`switch`, `upgrade`, `rollback`, `gc`)
run without root refuses up front with kind `invalid` (etcmerge cannot read a `0000` /etc/shadow, gc
could not delete root-owned trees), and `shell-spec --launcher chroot` drops its ownership warning.
`switch --apply-ownership` (root; refused before any download otherwise) does the same for the
deployment it activates, right after activation (`<root>/var` is seeded by then) and before gc;
when the image is already current it applies it if not yet applied, so it is idempotent. Its result
gets `"ownership": <report>|null` (null: not requested or already applied). `upgrade` keeps the
current deployment's mode: image-owned in, image-owned out. A root `switch` without the flag while
other deployments are image-owned warns. `--undo` lchowns everything under
the root (all deployments, `var`, `home`, blobs) to the owner of the root directory, sets directories
`| 0o700` (keeping a sticky bit) and files `| 0o600` without setuid/setgid, drops
`security.capability`, never follows symlinks, seals each deployment's `/usr` again, and clears
`ownership` in every record: proot and non-root commands work again.

## Session label

`containers.droidc.session` from the image config labels is the session's display name, recorded
as `session_label` and exported as `XDG_CURRENT_DESKTOP`; `null` when absent.

## Graphical session

droidc keeps no table of desktops. The image says how its session starts and how its pixels reach the
host compositor (Selkie's in-app Wayland compositor, listening on `$XDG_RUNTIME_DIR/wayland-0`):

| Label | Value |
| --- | --- |
| `containers.droidc.session.renderer` | `wayland`: the session compositor runs nested, as a Wayland client of the host compositor (KWin `--wayland-display`, cosmic-comp, gamescope, weston, sway, labwc...). `screencast`: it runs headless with a virtual monitor and exposes Mutter's `org.gnome.Mutter.ScreenCast`/`RemoteDesktop` D-Bus API (gnome-shell 49+, which has no nested mode); `droidc bridge` presents it. |
| `containers.droidc.session.exec` | JSON argv of the session compositor. Placeholders: `{width}`, `{height}`, `{scale}`, `{wayland_display}`. |
| `containers.droidc.session.services` | Optional JSON list of argv started first, in order, e.g. `[["pipewire"],["wireplumber"]]`. The services after `pipewire` start once its socket (`$XDG_RUNTIME_DIR/pipewire-0`, or `$PIPEWIRE_CORE`) answers, up to 10 s; `pipewire-pulse` is added after them when PipeWire is listed without it and the image has it. A service that fails (a non-zero status or a signal) within 5 s of starting is restarted (up to 3 times, 250 ms backoff doubling); every exit is logged with its status (#66). |

For example, in a Containerfile:

```Dockerfile
LABEL containers.droidc.session="GNOME" \
      containers.droidc.session.renderer="screencast" \
      containers.droidc.session.exec='["gnome-shell","--headless"]' \
      containers.droidc.session.services='[["pipewire"],["wireplumber"]]'
LABEL containers.droidc.session="gamescope" \
      containers.droidc.session.renderer="wayland" \
      containers.droidc.session.exec='["gamescope","-W","{width}","-H","{height}","--","steam"]'
```

Images without the labels (Bluefin LTS today) get the same keys from `<root>/session.json`, written by
`droidc session set --renderer R --exec JSON [--services JSON] [--name N] [--form-factors LIST]`; it
takes precedence over the labels and survives upgrades. `droidc session clear` removes it.

### Several sessions: `wayland-sessions` desktop entries

An image can offer more than one session (GNOME for a tablet, Phosh for a phone) the way a Linux
system offers them to its display manager: desktop entries in `/usr/share/wayland-sessions/`, with
`/usr/local/share/wayland-sessions/` overriding the same id (XDG_DATA_DIRS order). droidc reads the
standard keys and a few of its own:

| Key | Meaning |
| --- | --- |
| `Name`, `Comment` | Shown in the session picker. |
| `DesktopNames` | Exported, `:`-joined, as `XDG_CURRENT_DESKTOP` (else `Name`). `XDG_SESSION_DESKTOP` is the entry's id, as display managers set it. |
| `Hidden`, `NoDisplay`, `TryExec`, `Type` | As for any session entry: hidden, not displayed, `TryExec` not installed, or a `Type` other than `Application` leave the entry out, and hide the same id in a lower-precedence directory. |
| `X-Droidc-Renderer` | `wayland` or `screencast`, as the label. Without it the entry is listed but can't start: it is made for a display manager on a real display. The exception is a shell droidc knows runs nested in a Wayland compositor as shipped: Phosh (`DesktopNames` has `Phosh`) gets `wayland` and, unless `X-Droidc-FormFactors` says otherwise, `phone`, so an image that installs the phosh package offers it with no extra keys. |
| `X-Droidc-Exec` | The command for droidc, `Exec` syntax with the placeholders above. Default: `Exec`. |
| `X-Droidc-Services` | `;`-separated commands (`Exec` syntax) started first, as the services label. |
| `X-Droidc-FormFactors` | `;`-separated devices it suits: `phone`, `tablet`, `desktop`, `tv`, `watch`, `xr`, `car`. Frontends use it to offer the session that fits the device; droidc doesn't. The label session takes `containers.droidc.session.form-factors`. |

```ini
# /usr/share/wayland-sessions/sm.puri.Phosh.desktop, as phosh ships it, plus droidc's keys (optional for Phosh)
[Desktop Entry]
Name=Phosh
Comment=Phone Shell
Exec=phosh-session
Type=Application
DesktopNames=Phosh;GNOME
X-Droidc-Renderer=wayland
X-Droidc-FormFactors=phone
```

`droidc session list` gives every session in order (the override as id `override`, the label session
as `label`, then desktop entries by id) with `runnable`, and a `problem` for those that can't start,
and `default`: the first runnable one. `supervise --session --session-id ID` starts one by id; without
it the default starts. `shell-spec` carries the same list as `sessions`.

Every supervise run, before anything starts, makes `/tmp`, `/var/tmp` and `/dev/shm` `1777` when
they exist and are not (best effort; a deployment unpacked before sticky bits were kept, or a
tmpfs mounted `0755`).

`supervise --session`, in order: runtime dir, machine-id, session bus, a **system bus** on
`/run/dbus/system_bus_socket` (`DBUS_SYSTEM_BUS_ADDRESS`; nothing system-wide runs on it, but
gnome-shell 50 aborts without a connection), the `services`, then by renderer:

- `wayland`: `exec` with `WAYLAND_DISPLAY` = the host socket. For Phosh, droidc also defaults
  `WLR_BACKENDS` to `wayland` if it is unset, so phoc nests instead of trying DRM. When a nested
  Phosh session is available, `shell-spec` prepares a container-owned `phoc/phoc.ini` and binds it
  over `/etc/phosh/phoc.ini`; `supervise` copies the image's `/etc/phosh/phoc.ini` (else
  `/usr/share/phosh/phoc.ini`, else empty), setting `[output:WL-1]`'s `scale` to the session scale
  and removing its `mode` before starting Phosh. The bound file is updated in place. Chroot, whose
  launcher would create a missing bind target inside the deployment, binds over `/etc/phosh/phoc.ini` when
  the image has it, else over `/usr/share/phosh/phoc.ini` (the file `phosh-session` falls back to),
  else skips the bind with a warning; proot can bind a missing destination. `shell-spec` prepares
  the container's file either way, and `supervise` makes it if nothing did. phoc reads `phoc.ini`
  from its working directory unless given `-C`,
  so when the session's `Exec` starts `phoc` itself with no `-C`/`--config`, `supervise` adds
  `-C <container>/phoc/phoc.ini`, which is reachable under `/run/droidc/root` with or without the bind.
  A command given after `--` runs as an extra client.
- `screencast`: `exec` with `WAYLAND_DISPLAY` unset, then `droidc bridge --width W --height H` (or the
  command given after `--`). The bridge waits for the ScreenCast service, records a monitor with a
  linked RemoteDesktop session: the compositor's first monitor (`Meta-0` from `--virtual-monitor
  WxH`), or, when it was started with no monitor (`gnome-shell --headless` alone), a virtual one
  from `RecordVirtual` the size of the window. A `--virtual-monitor` keeps its size, so when the
  window changes size (the device turns) its frames are scaled to fit; a `RecordVirtual` monitor
  takes the size its consumer asks for, so the bridge restarts its capture at the window's new size
  and Mutter resizes that monitor in place, keeping its scale and the session. It reads frames from
  `gst-launch-1.0 pipewiresrc autoconnect=false` (the image's own PipeWire client: the static droidc
  can't load libpipewire), linked to Mutter's node with `pw-link` (or droidc's native PipeWire client
  when the image lacks `pw-link`) because WirePlumber's policy won't
  link a stream to a stream (`target-object` fails with "target not found"), presents them as one fullscreen `xdg_toplevel` over `wl_shm`, and sends the toplevel's
  pointer, touch and key events (evdev codes) back through RemoteDesktop. It also joins the session's
  clipboard (RemoteDesktop `EnableClipboard`, `SelectionRead`, `SetSelection`, `SelectionWrite`) to
  the host's `wl_data_device` selection, for text, so copy and paste reach the host and, through
  Selkie, Android. And it keeps the host's `zwp_text_input_v3` enabled while focused, typing each
  `commit_string` with `NotifyKeyboardKeysym` (a keysym per character, so GNOME's own layout
  applies) and each `delete_surrounding_text` as BackSpace and Delete: the Android keyboard's
  voice typing and pasted text arrive whole.

The buses start without the host's `WAYLAND_DISPLAY` and with `XDG_SESSION_TYPE`/`XDG_CURRENT_DESKTOP`
already set; once the session compositor's own `wayland-N` socket appears, droidc passes it to
`UpdateActivationEnvironment`, so D-Bus-activated apps open in the session, not on the host compositor.
The session bus is the container's (see "One bus per container" below), shared with its terminals.

Nothing in a droidc desktop runs `/etc/profile.d/flatpak.sh` (the shell is not a login shell) or, for
the shell, systemd's `60-flatpak` environment generator (it is not a unit), which put Flatpak's
exports on `XDG_DATA_DIRS` on a booted host. Without them an installed Flatpak was missing from the
app grid and search (#294). So `droidc supervise` and `droidc user-services` put the user's
(`$XDG_DATA_HOME/flatpak/exports/share`) and the system's (`/var/lib/flatpak/exports/share`) exports
in front of `XDG_DATA_DIRS` (or the XDG default) before they start anything, each once, when the image
has `/usr/bin/flatpak` (`data_dirs.rs`). They are listed even before the first install creates them,
as Flatpak does; GLib picks the directory up when it appears. Installations added through
`/etc/flatpak/installations.d` are not listed.

Terminals get the session's display too (#169). droidc writes `$XDG_RUNTIME_DIR/droidc/session.env`
(mode 0600, owned by the supervising pid) with `WAYLAND_DISPLAY` and the `XDG_*` desktop variables once
the compositor's socket appears, and adds `DISPLAY` and `XAUTHORITY` once Xwayland on the session's
`/tmp/.X11-unix/X<n>` answers a client. Mutter makes two such sockets; the first is the session's. A plain `droidc supervise -- …` (how Selkie starts a terminal) that has no
`WAYLAND_DISPLAY` of its own takes the record's variables, but only while its Wayland socket still
answers; `DISPLAY` and `XAUTHORITY` only while that X socket answers. The session removes the record when
it ends, and a stale one is ignored rather than trusted.

An X server that takes no clients is worse than none: whatever finds its `DISPLAY` waits for ever (#342).
So when the session's hasn't answered for two minutes, droidc says so in the session's log and takes
`DISPLAY`, `XAUTHORITY` and `GNOME_SETUP_DISPLAY` out of the bus's activation environment and the user
manager's. Programs started from there or from a terminal then use Wayland, or fail at once. Those the
compositor starts itself still inherit its own `DISPLAY`.

Before the compositor starts, and again when the session ends, droidc clears what dead sessions left
(#12): `wayland-N` sockets that refuse connections and whose `.lock` nobody holds (libwayland keeps an
exclusive `flock` on it), `/tmp/.X11-unix/X<n>` sockets that refuse connections with their
`/tmp/.X<n>-lock`, and `.mutter-Xwaylandauth.*` once no X display answers. Nothing is judged by pid:
the guest shares Android's PID namespace, and Xwayland's own `kill(pid, 0)` check takes a reused pid
for a live server, so each crashed session pushed the next to another display number. droidc also
makes `/tmp/.X11-unix` and `/tmp/.ICE-unix` (mode 1777), as systemd-tmpfiles does at boot on a host:
without the first, KWin starts no Xwayland.

The session ends when the session compositor, the bridge or the given command exits; every service
started for it is then stopped (TERM, then KILL after 3 s), and with `systemd --user` the session's
target is stopped and `WAYLAND_DISPLAY` dropped from the manager's environment. The container's bus
and user manager stay for its other supervisors. Both buses are `dbus-daemon`
when the image has it, else `dbus-broker` with droidc as its controller, as below.

Verified on Bluefin LTS (gnome-shell 50.0, x86_64, no GPU, unprivileged bwrap sandbox): mutter creates a
"surfaceless renderer without GPU" (llvmpipe), extensions load, frames arrive through
ScreenCast → PipeWire → gst, and `NotifyKeyboardKeycode` input toggles the overview. Through Selkie's
compositor (headless build on Linux) the chain runs at about 50 fps for cursor motion at 1280x800;
heavy GNOME animations (overview with blur) render at a few fps on llvmpipe. Requirements on the
image for `screencast`: `gst-launch-1.0` with the PipeWire plugin and a PipeWire session
(e.g. `services=[["pipewire"],["wireplumber"]]`). On Android, PipeWire's Flatpak check
(`/proc/<pid>/root`) fails for every client and restricts it to nothing, so Selkie sets
`PIPEWIRE_REMOTE=pipewire-0-manager` (the default configuration's unrestricted socket) for the session.
Before starting the built-in bridge or its compositor, droidc checks for `gst-launch-1.0`,
`pipewiresrc` in the guest and reports a missing prerequisite by name. If `pw-link` is present,
its version check must also succeed. Without it, the bridge discovers the video ports and creates
the link directly through PipeWire's native socket protocol, keeping the connection open for the
capture's lifetime so the link is removed on teardown. A custom
command replacing the bridge does not need these checks. GStreamer's diagnostics remain on stderr
and early pipeline failures include their recent stderr in the bridge error.

Software rendering and heavy extensions (#67): with `LIBGL_ALWAYS_SOFTWARE` set (or `GALLIUM_DRIVER` a
software rasteriser), a `gnome-shell` session adds `blur-my-shell@aunetx` to `org.gnome.shell
disabled-extensions` before the shell starts, because on llvmpipe it repaints the whole frame for as
long as a notification banner is shown (GNOME holds banners while nobody touches the session), which
kept three to six cores busy on a Galaxy Tab S11. droidc does this once per extension and notes it in
`$XDG_STATE_HOME/droidc/software-render-disabled`: an extension turned back on in Extensions stays on,
and a session with a GPU takes back what droidc turned off. The value is read back before it counts
(`gsettings` exits 0 when dconf could not save). The image is not changed.

Settings daemons (#68): a `gnome-shell` session has no `gnome-session`, and the image's
`org.gnome.SettingsDaemon.*.target` units require `gnome-session-initialized.target`, so systemd won't
start them. The daemons themselves only try to register with `org.gnome.SessionManager` and carry on
when that fails, so droidc starts the binaries (from each unit's `ExecStart=`, else `gsd-<plugin>` in
`/usr/libexec`, `/usr/lib/gnome-settings-daemon` or `/usr/lib`) as watched session services:
A11ySettings, Color (night light), Datetime, Housekeeping, Keyboard, MediaKeys and Sound once the
shell's Wayland display is up, and XSettings (X11 apps' theme, fonts and scale) once its X display
answers. Left out: Power (Android owns suspend and the screen), ScreensaverProxy (it only forwards to
the session manager), and Sharing, Wacom, Smartcard, UsbProtection, PrintNotifications, Rfkill and Wwan.
A daemon whose bus name already has an owner is left alone.

## `supervise`

`droidc supervise -- cmd...` runs inside the guest: creates `XDG_RUNTIME_DIR` (0700) if needed, joins
the container's session bus and exports `DBUS_SESSION_BUS_ADDRESS`, runs `cmd` as a child, reaps all
children and exits with the command's status (the command runs even if no bus could be started).
It marks itself a child subreaper first: under proot the guest has no PID 1, so orphaned daemons
would otherwise go to the host's init and never be seen to exit.

### One bus per container (`droidc user-services`)

Every supervisor in a container (each terminal, the desktop) uses the same session bus, or the same
`systemd --user` with `--systemd`. It belongs to a keeper, `droidc user-services`, not to whichever
supervisor came first, so a terminal's bus no longer dies with the desktop (#8):

- Each supervisor holds a shared `flock` on `$XDG_RUNTIME_DIR/droidc/lease` while it runs. The keeper
  holds `droidc/keeper.lock` exclusively and writes `droidc/state.json` (`bus`, `systemd`,
  `system_bus`) once the bus answers. Locks go with their holder, so nothing depends on pids, which
  Android reuses.
- A supervisor that finds no keeper starts one (in its own session, output in
  `droidc/user-services.log`, or on ours with `DROIDC_SYSTEMD_STDIO=inherit`) and waits for its state.
  The first keeper's `--systemd` decides for the container; `--systemd=on` against a container already
  running without systemd is an error.
- The keeper stops its services once no supervisor has held the lease for `DROIDC_USER_LINGER` seconds
  (10). It decides while holding the lease exclusively and lets go of `keeper.lock` first, so a
  supervisor arriving meanwhile waits and then starts a fresh keeper, never joins a leaving one.
- A bus or user manager that exits is started again on the same socket (backoff from 1 s to 30 s).
  The published address has no `guid`, so it stays valid across a restart.
- An inherited `DBUS_SESSION_BUS_ADDRESS` is used only if it answers; a dead one is dropped.
- Under proot the keeper is tied to the proot that started it: proot waits for everything it traces,
  or with `--kill-on-exit` (Selkie) kills the keeper when the session that started it ends. A host
  running a proot per session should start `droidc user-services --stay` in a proot
  of its own, stop it when the container's last session ends, and give the sessions
  `DROIDC_USER_SERVICES_WAIT` (seconds to wait for that keeper before starting one themselves).

The bus is `dbus-daemon --nofork` (session configuration)
when the image has it (Bluefin LTS does). Images with
only `dbus-broker` (CentOS Stream 10 bootc, AlmaLinux 10, Fedora 44 and later) get `dbus-broker`
itself, with droidc doing what `dbus-broker-launch` would (`broker.rs`): the launcher hands every
activation to systemd and fails on start without it (#173, #194). droidc spawns
`dbus-broker --controller FD --machine-id ID` and, on that peer-to-peer controller connection,
adds a non-blocking listener on `$XDG_RUNTIME_DIR/bus` with an allow-all policy (the session
configuration's), registers a name for each `.service` file in the session service directories
(`XDG_RUNTIME_DIR`, `XDG_DATA_HOME`, `XDG_DATA_DIRS`, first file wins), starts a name's `Exec=` when
the broker asks for it (with the activation environment and `DBUS_STARTER_*`), and fails the
activation if the service exits with an error or hasn't taken its name in 25 s. The system bus is
the same with droidc's system service directory (see `system_bus_config`). Everything is spawned
with `posix_spawn`, never fork: musl's x86_64 `fork()` is the `fork` system call, which Android
refuses an app (`ENOSYS` on the emulator).

### The user manager (`droidc user-manager`)

Where the image's `systemd --user` doesn't run, the keeper starts `droidc user-manager` beside the
session bus: [rookery](https://github.com/droidc-dev/rookery)'s manager, on the user's units. It
runs the user's timers: it starts `timers.target`, which brings up every enabled `.timer` unit, and
starts their services when they elapse (`OnCalendar=`, in the system's time zone, and the monotonic
`On...Sec=` settings). And it answers as `org.freedesktop.systemd1`, so units can be started,
stopped and looked at by name. The session's own services (the desktop, sound, portals) are still
started by the supervisor and by bus activation: the manager doesn't start `default.target`.

- `systemd1` is served under its name on the session bus and on
  `$XDG_RUNTIME_DIR/systemd/private`, the socket `systemctl --user` connects to; neither is taken
  where something already answers. It is a part of the interface: `StartUnit`, `StopUnit`,
  `RestartUnit`, `TryRestartUnit`, `ReloadUnit`, `ReloadOrRestartUnit`, `GetUnit`, `LoadUnit`,
  `ListUnits` (and `Filtered`, `ByPatterns`), `ResetFailed`, `ResetFailedUnit`, the `JobNew` and
  `JobRemoved` signals, and a unit's `Id`, `Description`, `LoadState`, `ActiveState` and
  `SubState`. That carries `systemctl --user start|stop|restart|is-active|list-units`. There is no
  `enable`, no transient units (`systemd-run`), and `daemon-reload` answers without doing anything.
- A unit is read when it is first asked for, with what it requires, and stays as it was read.
  `systemctl is-active` on a unit that was never asked for is told there is no such object, where
  systemd says `inactive`.
- A `Type=dbus` service counts as started once its `BusName=` has an owner on the session bus; the
  manager asks the bus four times a second while one is starting. Such a unit requires
  `dbus.socket`, as under systemd, so the image's unit of that name must be there; rookery takes a
  socket unit as up without listening on it, and the bus is the keeper's.
- A `Type=notify` service is given `$NOTIFY_SOCKET` (`$XDG_RUNTIME_DIR/droidc/notify`) and
  counts as started when it says `READY=1` there. Specifiers have the user's values: `%t` is
  `$XDG_RUNTIME_DIR`, `%h` the home directory, `%U` and `%u` the user, and the machine's and
  `os-release`'s for the rest.
- With no timer enabled and nothing to answer on, it exits at once. The timers are read at start:
  one enabled later runs when the container's services next start, or when it is started by name.
- After each step it writes when the next timer elapses to `$XDG_RUNTIME_DIR/droidc/next-timer`, as
  one line: seconds since 1970, then `wake` if a timer elapsing then set `WakeSystem=`, else `sleep`.
  The file is replaced in one step and removed when no timer is waiting. A host reads it to wake the
  device for a timer that asked: nothing in the guest can do that on Android. With `systemd --user`
  running the timers, the keeper starts `droidc user-timers` instead, which asks it every 30 seconds
  when its next timer elapses and writes the same line.
- While a timer is waiting it sleeps at most a second at a time, which is how soon it notices that the clock was set or the
  device slept (a monotonic clock stops in suspend, and nothing tells a process that it did).
- `Persistent=`, `AccuracySec=` and `RandomizedDelaySec=` are read and not acted on yet.

### Network interfaces (`ifshim`)

Android refuses an app's `NETLINK_ROUTE` socket (apps targeting API 30 and up), so glibc's
`getifaddrs()` and `if_nameindex()` fail with `EACCES`, and with them Node's
`os.networkInterfaces()`, Python's `socket.if_nameindex()` and `hostname -I` (Selkie #14).
`/usr/lib/droidc/ifshim.so` (`DROIDC_IFSHIM`, empty turns it off; `crates/ifshim`, built against
glibc 2.28) answers both from the ioctls that still work (`SIOCGIFCONF` and the per-interface
`SIOCGIF*`), plus `/proc/net/if_inet6` and `/proc/net/dev` where they are readable. It calls the
real function first, so it changes nothing where netlink works.

The shim also makes `socket(AF_NETLINK, ..., NETLINK_AUDIT)` fail with `EPROTONOSUPPORT`,
regardless of socket type. Android denies audit sockets with `EACCES`, which Red Hat's sshd
treats as fatal during login; reporting audit as unavailable lets audit-aware programs continue
without it. All other `socket()` calls are forwarded unchanged.

supervise prepends it to its own `LD_PRELOAD` before it starts anything, so the shell, the buses
and the session inherit it; proot's environment stays clean (proot is bionic). It does so only when
the file exists and the guest's `/bin/sh` runs on glibc's loader: a glibc library preloaded into a
musl process stops it from starting. Programs that open netlink themselves (`ip`, Go's
`net.Interfaces()`, static binaries) are not covered.

The launcher can also provide a **guest-only** `/etc/ld.so.preload` so glibc processes started
with a clean environment load both shims. Selkie must implement this: droidc does not currently
generate or bind this file. For a glibc guest, after selecting and binding the installed, enabled
shims at their guest paths, the launcher must bind a generated file over the guest's
`/etc/ld.so.preload`, containing those paths, one per line. Preserve any image-provided preload
entries in the generated file, and keep it available for the lifetime of the guest and its
spawn-server. Do not write the host's `/etc/ld.so.preload` or pass guest `LD_*` variables to host
proot or helpers. Do not include cgshim: it is specific to `systemd --user`. Do not add these glibc
shims for musl guests (#116), missing shims, or shims disabled by the launcher. Because this file
affects all glibc processes in its filesystem view, `DROIDC_IFSHIM=""` or `DROIDC_USBSHIM=""` in
an individual child cannot undo a file entry; opt out when constructing the launcher's file instead.
Sandbox filesystem views only inherit it when their `/etc/ld.so.preload` and shim paths are visible.
Static binaries and direct netlink callers still need the separate netlink work (Selkie #14).

If `hostname -I`, Node's `os.networkInterfaces()` or glibc interface enumeration fails with
`Permission denied` in a process on Android, network interfaces may be unavailable because that
process did not load ifshim. Run `droidc doctor` from that environment inside the guest: it reports
whether `LD_PRELOAD` or `/etc/ld.so.preload` contains `ifshim.so` or the path named by
`DROIDC_IFSHIM`, with a hint when neither does. `--json` returns `network_shim` with `state`
(`configured`, `missing`, or `unknown` if the file cannot be read), `ld_preload` (boolean),
`ld_so_preload` (boolean or null if unreadable), and `hint`. This checks configuration, not actual
loading: droidc itself may be static, loader errors can prevent loading, and a file may have changed
since another process started. Check the affected process's mapped libraries (`/proc/<pid>/maps`),
the guest preload file and shim bind; `LD_PRELOAD` alone does not show file-based preloads. A missing
shim is not the only possible cause, and direct netlink and static programs cannot use this shim.

### USB devices (`usbshim`)

`/usr/lib/droidc/usbshim.so` (`DROIDC_USBSHIM`, empty turns it off; `crates/usbshim`) lets
`fastboot`, `adb` and other usbfs programs in the guest reach a USB device the person allowed in
Android (#100). Selkie writes placeholder `/dev/bus/usb/BBB/DDD` files and matching
`/sys/bus/usb/devices` entries for granted devices; when a program opens a placeholder, the shim
asks Selkie over an abstract socket and returns the usbfs fd from `UsbManager.openDevice()`, passed
with `SCM_RIGHTS`. supervise preloads it the same way as ifshim, and sets `ADB_LIBUSB=0` so adb
uses its usbfs backend. Details, including re-enumeration into the bootloader:
[design/usb.md](design/usb.md).

### Which Flatpak a process is, and process 1 (`procshim`)

`/usr/lib/droidc/procshim.so` (`DROIDC_PROCSHIM`, empty turns it off; `crates/procshim`) makes
`/proc/PID/root/.flatpak-info` read as it does where Flatpak has namespaces (#344). flatpak-portal and
xdg-desktop-portal open that file to know which app calls them. Without it `Flatpak.Spawn` is refused,
and with it Chromium's and Electron's sandbox and the image loaders of GTK 4 apps (glycin). The shim asks
the spawn-server about the pid and:

- for a process in a Flatpak's sandbox, opens the info the server passes with `SCM_RIGHTS`;
- for a program of the guest's own, reports no such file, which means a program outside any sandbox;
- when the server can't tell or can't be reached, refuses with `EACCES`. "No such file" there would give
  a sandboxed app the rights of one outside.

`NSpid` in `/proc/PID/status` gets a second pid in a program that has met a Flatpak: flatpak-portal tells
an app the pid of a process it had started from the last but one, and there is one pid namespace here.
The shim also answers `/proc/1/cgroup` with `0::/init.scope`, as on a host whose process 1 is systemd,
when the real one can't be read (#342). Android hides other users' processes, process 1 among them, and
libsystemd reads that file in every lookup of a process's unit or session, to learn where the tree starts.
Without it `sd_pid_get_user_unit` gives "No such process" instead of "in no unit". GNOME Shell carries on
without systemd's help for the second, but for the first it gives X11 up and leaves an Xwayland that
serves nobody. `tests/x11.sh` runs a GNOME session on such a `/proc`.

supervise preloads the shim the same way as ifshim. Static programs, and those that make system calls
themselves, do not go through it.

### Game controllers in root mode (`droidc gamepad`)

Android gives a controller's input to the app on screen, so the host has it and the guest doesn't.
In root mode the host runs `droidc gamepad --join PIDFILE` as root and writes what each controller
does to its standard input, a line at a time (`add ID VENDOR PRODUCT NAME`, `key ID CODE 0|1`,
`abs ID CODE VALUE`, `syn ID`, `remove ID`; `gamepad.rs` has the codes and ranges). Each controller
becomes a kernel input device made through `/dev/uinput`, with the buttons and axes of the
kernel's gamepad layout and `FF_RUMBLE`, so a game reads it as one plugged into a PC. Rumble a game
uploads and plays is written back (`rumble ID STRONG WEAK MS`, `stop ID`) for the host to play on
the real controller.

- The container's `/dev` is its own, and a sealed container can't make a device node, so the new
  `/dev/input/eventN` is bind-mounted into the container the pid file names, from outside, and
  opened to everyone first (inside, its owner is nobody). Nothing announces it: a program that
  waits for udev to tell it about a new device won't see it; one that looks in `/dev/input` will.
- The device is the whole machine's while it exists. Android sees it too, as another controller,
  so the host must tell its own devices apart (Selkie names them).
- Not offered without root: nothing but root may open `/dev/uinput`. There the host plays the device
  itself (Selkie does it in proot, which answers for `/dev/input/eventN`). `version` lists `gamepad`.
- Not yet tried on a device. The lines and the call numbers are tested; the calls are not.

### A headset for the guest's apps (`xrshim`)

`crates/xrshim` is an OpenXR runtime: a library the guest's own OpenXR loader loads into an app, in
place of Monado or SteamVR. It owns no display and no tracking. It hands the session to the host
app over the abstract socket named by `DROIDC_XR_SOCKET`, and the host decides whether and when
the app is shown.

`droidc supervise` offers it when the host named a socket, the library is installed
(`/usr/lib/droidc/xrshim.so`, or `DROIDC_XRSHIM`; empty turns it off) and the image didn't choose a
runtime itself: it writes the runtime's manifest to `$XDG_RUNTIME_DIR/droidc-openxr.json` and sets
`XR_RUNTIME_JSON` for everything it starts. `droidc --version` lists the feature as `openxr`.

The protocol (`crates/xrshim/src/proto.rs`, version 1) is one stream of length-prefixed
little-endian messages; the guest speaks first:

| From | Message | Carries |
|---|---|---|
| guest | `Hello` | protocol version, the app's and engine's names, headless or OpenGL, the extensions it enabled |
| host | `System` | whether there is a headset for this app (and why not), one eye's recommended size |
| guest | `Session` | a session exists; the interaction profiles the app has bindings for |
| host | `State` | where the host wants the session: hidden, visible, focused, or exit, with a reason. Any time |
| guest | `Wait` | the app is ready for its next frame |
| host | `Frame` | when it will show, the frame period, whether to draw, the head's pose, each eye's pose and field of view |
| guest | `Submit` | both eyes side by side as RGBA, top row first (0 by 0: nothing drawn) |
| guest | `Ended`, `Bye` | the session, then the instance, is gone |

The app sees a session that stays `IDLE` until the host's first `State` (the user's answer), and
that then moves only by OpenXR's legal steps: `READY`, and after `xrBeginSession` `SYNCHRONIZED`,
`VISIBLE`, `FOCUSED`; back down through `STOPPING` to `EXITING` when the host says exit. A host
that closes the socket is an exit. The host paces the app: `xrWaitFrame` returns when `Frame`
arrives, or after two seconds with "don't draw". Time is `CLOCK_MONOTONIC` on both sides.

What an app gets: OpenXR 1.0, one stereo session, head tracking, `VIEW` and `LOCAL` spaces, and
one of no graphics (`XR_MND_headless`), OpenGL (`XR_KHR_opengl_enable`, `XR_MNDX_egl_enable`) and
Vulkan (`XR_KHR_vulkan_enable`, `XR_KHR_vulkan_enable2`). A swapchain image is an ordinary texture
or `VkImage` in the app's own context or device; the runtime reads it back when the app releases
it, on the app's thread, with `glReadPixels` or a copy on the app's queue that it waits for, and
sends the two eyes at `xrEndFrame`. A Vulkan image can have two layers, one for each eye, for an
app that draws both at once. That is a copy per frame, which costs little next to software
rendering, and more where the guest has a GPU. It needs no Vulkan extension, so any driver will do,
Mesa's Venus over a host's socket included; which one is the app's environment to say. Frames of a session the host has hidden are not sent.

Limits, on purpose and known: actions can be created and attached but are never active (no
controller or hand reaches the guest); one projection layer, no depth, no quad layers, opaque
blending only; `STAGE` space is not offered because the
host's floor height isn't known. An abstract socket's name can be taken by any program on the
device, so when the host sets `DROIDC_XR_UID` the runtime refuses a listener of any other user.

Checked here: the protocol, the lifecycle and the frame copy by unit tests; the whole API against
a host played by the test (`tests/runtime.rs`); and once by hand with the stock loader and
`hello_xr -g OpenGL` on Mesa's llvmpipe, which ran a session from start to stop and delivered
stereo frames. Vulkan is checked by a small app in `tests/vulkan.rs` against Mesa's lavapipe, a real
driver in software. Not checked: Vulkan through the stock loader or from an engine, on a hardware
GPU or over Venus; anything inside a guest under proot, on arm64, with EGL or Wayland contexts, or
with any host on a real headset.

### Buffers for a nested compositor (`bufshim`)

`/usr/lib/droidc/bufshim.so` (`DROIDC_BUFSHIM`, empty turns it off; `crates/bufshim`) lets a
compositor that runs inside the guest and presents to the host's Wayland compositor (gamescope with
`--backend wayland`) start on software Vulkan. gamescope needs a Vulkan device that exports its
images as dma-bufs; lavapipe makes those by wrapping a memfd with `/dev/udmabuf`, which an Android
app does not have. Where the device is missing, the shim answers `UDMABUF_CREATE` with a duplicate
of the memfd, and stands an already-readable eventfd in for a file `epoll` refuses (a compositor
polls a buffer to learn that rendering has finished; here it has by the time the buffer is handed
over). The host's compositor must take such a buffer through `zwp_linux_dmabuf_v1` by mapping it,
which Selkie's does.

Drawing has to be finished before the buffer is handed over, because the stand-in has no fences of
its own. KWin with llvmpipe only flushes, unless EGL offers native fences, and the host then showed
frames with blocks missing. llvmpipe offers them when it can export a sync file from a dma-buf once
at start, so the shim answers that (`DMA_BUF_IOCTL_EXPORT_SYNC_FILE`) with an eventfd that has
already signalled. llvmpipe finishes its drawing before it gives a fence out.

A real `/dev/udmabuf` is left alone, and so is everything on a GPU driver.
supervise preloads it the same way as ifshim.

### `--systemd=off|auto|on` (opt-in while it is proven)

bootc images are systemd images, and GNOME depends on `systemd --user` (session services,
`org.freedesktop.systemd1` for dbus-broker activation and app scopes). With `--systemd=on`,
the container's keeper runs the image's own `/usr/lib/systemd/systemd --user` instead of a bare bus,
with the system bus and `droidc login1` its units expect:

- `/usr/lib/droidc/cgshim.so` (`DROIDC_CGSHIM`; `crates/cgshim`, built against glibc for the guest's
  arch) is preloaded into it. systemd refuses to start without a writable cgroup2 tree, and an app
  has none; the shim makes the plain directory bound at `/sys/fs/cgroup` (`shell-spec` `systemd.binds`,
  bind it after `/sys`) look like cgroup2 (statfs magic, `/proc/<pid>/cgroup`, the `cgroup.*` files on
  `mkdir`, `rmdir`, append-mode `cgroup.procs`) and makes systemd 257's `posix_spawn(SETCGROUP)` a
  plain spawn followed by a `cgroup.procs` write.
- the keeper creates `/run/systemd/system` (systemd's `sd_booted()` test), starts the image's journald
  (a bounded, readable socket stand-in is the fallback),
  and runs `cgroups.rs`: a poller that does what the kernel would, keeping `cgroup.procs` and
  `cgroup.events` (`populated`) current and honouring `cgroup.kill`. Membership comes from the pids
  systemd appends, forks, and `INVOCATION_ID` for orphans. Without it a finished unit never ends.
- The session bus is then the image's `dbus.socket`, started by systemd itself, so activation works.
  Its service is `dbus-daemon` whenever the image has it: `dbus-broker-launch` can't run under proot
  (`launcher_connect` fails with `ENOENT` or `ENOMEDIUM`, droidc#173). Drop-ins in
  `$XDG_RUNTIME_DIR/systemd/user/{dbus,dbus-broker}.service.d/` replace the broker's command, since an
  alias in `/etc/systemd/user` outranks that directory. Once the socket is up the keeper checks that
  a bus answers on it; if none does, `on` fails and `auto` stops `systemd --user` and starts a bus
  itself (`dbus-daemon`, or `dbus-broker` with droidc as its controller on images like CentOS Stream
  10 that ship only the broker), rather than leave a socket that accepts clients and never replies.
  An image with neither has nothing to fall back to, so `auto` keeps `systemd --user` and its socket
  and warns (droidc#194).
- Runtime masks disable Podman auto-update on the fake cgroup tree and the native document portal
  when FUSE cannot be opened. GNOME and GTK portal backends are conditioned on the user manager's
  display environment and stop with `graphical-session.target`; the next graphical session resets
  only those backends' failed state. The bus starts portals through `droidc portal-start`, so one that
  can't start is an error at once rather than a 25 s wait, and an app opened without a session has them
  too (#399). See [`android-integration.md`](android-integration.md) for
  non-FUSE file-chooser support and limitations.
- `auto` uses it when the image has systemd and the shim exists; `off` (default) keeps
  `dbus-daemon` and the session's own services. Not verified on Android yet: see
  [`systemd-on-proot.md`](systemd-on-proot.md).

`journalctl --user [-u UNIT] [-f]` reads the native guest journal. If journald cannot run,
`droidc log --read [-u UNIT] [-f]` reads the bounded fallback at
`$XDG_RUNTIME_DIR/droidc/journal.log` (use full unit names). The fallback is not readable by
`journalctl`. `DROIDC_JOURNAL=stderr` additionally prints records;
`DROIDC_LOGCAT=auto|debug|info|warn|error` additionally forwards them to Android's log
([`android-integration.md`](android-integration.md)).

## Root in the guest (`spawn`, the sudo/su/pkexec shims)

`sudo`, `su` and `pkexec` fail under proot like a broken image: the setuid bit does nothing, so they
cannot become root (Selkie #9). A shim inside the guest cannot fix that by starting a second proot
itself, because the guest is already traced by proot and proot is not in the image. So droidc splits
it across the proot boundary:

- `droidc spawn-server --socket NAME --uid U -- <launcher...>` runs on the host (Selkie starts it with
  the container's own proot argv plus `-0`). It listens on the abstract socket `NAME`, checks each
  caller's uid (any app can reach an abstract socket), and for each request starts the launcher — a
  second proot in the same container, as fake root — running the requested command.
- In the guest, `/usr/bin/sudo`, `/usr/bin/su` and `/usr/bin/pkexec` are the guest droidc,
  dispatched by `argv[0]`: `shell-spec` lists them under `shims` (proot only), and the launcher binds
  its guest droidc over each, as it binds `/usr/bin/droidc`. The shim parses the usual options, connects to
  `$DROIDC_SPAWNER`, passes its own stdin/stdout/stderr over the socket (`SCM_RIGHTS`) so the root
  command shares the terminal, and exits with its status. Terminal signals are forwarded.
- The request carries only a command, a working directory and an environment (the caller's, minus
  what `sudo` drops — `LD_PRELOAD` and the like — with root's `HOME`/`USER`). The rootfs, the binds
  and the `-0` are the server's: the guest never chooses them. Only root is offered (`-u root`).
  `sudo -n` / `--non-interactive` (also combined, as in `-nE`) never waits for the host: unless the
  host has already allowed everything (`remember`), it fails at once with `sudo: a password is
  required` and status 1, and no approval is asked for. `sudo -nv` answers the same way.
  The server filters unsafe variables again and sets its own `DROIDC_SPAWNER`, so nested shims
  still work. When the launcher binds ifshim and the guest droidc, a guest-side exec step restores
  only `LD_PRELOAD=/usr/lib/droidc/ifshim.so`, if the file exists and `/bin/sh` runs on glibc.
  `DROIDC_IFSHIM=""` still disables it. Caller-supplied preloads stay discarded, and the host's
  proot never receives the guest preload.
- This is proot's fake root, as DroidDeck already uses, not real privilege: nothing escapes the app's
  uid. On chroot (real root) the shims are not bound, so the image's own setuid binaries are used.

Per container there is one spawn-server, on a socket named for the container. Rootless podman is not
handled: it sets up a user namespace before any runtime, which proot cannot give.

Flatpak's `bwrap` is the fourth shim (`bwrap.rs`). Flatpak runs every app, install trigger and D-Bus
proxy under bubblewrap, which needs user namespaces that Android does not give apps. The shim parses
bubblewrap's argv in the guest: it expands `--args`, resolves every bind source with the guest's own
`realpath`, reads `--file`/`--bind-data` and `--seccomp` descriptors, and applies the environment
options. It sends that as a `sandbox` request, with every other descriptor it has open (Flatpak passes
some to the app), and the spawn-server starts a sibling proot:

- The rootfs is a fresh staging directory (`$DROIDC_SANDBOX_DIR`, else `$PROOT_TMP_DIR`, else the temp
  dir), where `--dir` and `--symlink` are made and `--tmpfs` and data files get directories and files of
  their own. Each bind's guest source becomes a host path through the server's own launcher (its `-r`
  and innermost `-b`), and a bind of a guest directory carries the launcher's binds below it. A source
  that resolves (on the host, following links) outside the rootfs and the launcher's binds is refused.
  A later mount at or above an earlier one hides it, as in bubblewrap. Mount points the sandbox owns are
  made before the mount, as bubblewrap makes them.
- Under `--link2symlink` a hard link is an absolute symlink to a host path next to the first link of its
  set, anywhere in the guest (bootc's `/usr` links into `/sysroot/ostree/repo`, a Flatpak checkout into
  `/var/lib/flatpak/repo`). So the rootfs and the launcher's directory binds are also bound at their
  own host paths in the sandbox, where the chains resolve and nothing else looks.
- The launcher's own flags are kept (`--kill-on-exit`, `--link2symlink`), `-0` only when the caller is
  (proot's) root, and descriptors are put back at their numbers. `--info-fd` gets the pid of the
  sandbox's first process (not proot's: `flatpak kill` kills that pid),
  `--json-status-fd` the pid and the exit code, `--sync-fd` closes when the sandbox ends, and the
  sandbox is killed when the shim goes (it kills the sandbox's process group when the shim's
  connection closes). `--die-with-parent` makes the shim go with its caller: it sets
  `PR_SET_PDEATHSIG(SIGKILL)` on itself before anything else and refuses to run if its parent is
  already gone, as bubblewrap does for the sandbox (#347). The staging directory is removed
  afterwards.
- The command gets the caller's environment, as with bubblewrap, but proot does not: it runs on the
  host, and the host's linker would act on the guest's `LD_*` (ifshim and cgshim in `LD_PRELOAD`) and
  refuse to start it. proot starts with `PROOT_*` and the rest, and when the request has loader
  variables the guest droidc is bound in the sandbox at `/run/droidc/sandbox-env`, sets them and
  `execvp`s the command.
- It is a filesystem view, not isolation: no namespaces (`--unshare-*`, `--userns`, `--pidns` are
  ignored), no seccomp, `--ro-*` binds are writable and overlays are refused.
- `--lock-file`s are held by the shim until the sandbox ends. Flatpak calls an instance running while
  its `.ref` is locked, so `flatpak ps` lists it.
- A portal finds out which app a caller is from `/proc/PID/root/.flatpak-info`, and `/proc/PID/root` is
  the host's root for every process under proot. So the spawn-server keeps the `/.flatpak-info` that
  Flatpak gave each sandbox, and answers for a pid (`{"identify": PID}`) with the sandbox it is in: by
  its tracer, which is that sandbox's proot and which no process can change, or under the direct
  launcher by its ancestors. `procshim` (below) puts that answer where portals look. The app's own copy
  of the file is writable, and nothing reads it.
- The spawn-server refuses every other request from inside a Flatpak's sandbox. Its socket is an
  abstract one, which a sandbox shares, and an app that could ask there would get a root command, or a
  sandbox that says it is another app.

`--session` also starts `droidc login1`, a stand-in for `systemd-logind` on the system bus (one session,
one seat, always active; `TakeDevice` and power operations refused), and sets `XDG_SESSION_ID=1`,
`XDG_SEAT=seat0` and `XDG_SESSION_CLASS=user` (the class login1 reports; units such as LocalSearch's
are conditioned on it, as `pam_systemd` exports it into the user manager).

The system bus also has `droidc polkit`, a stand-in for `polkitd` (`polkit.rs`): it authorizes the
app's uid and root, which is every process in the guest, never asks for a password and keeps no
temporary authorizations. It is no more than the guest already has through `sudo`. Its point is
`flatpak-system-helper`, the only system service the system bus starts on demand (`SYSTEM_ACTIVATABLE`
in `supervise.rs`; the bus has a configuration of its own, typed `system`, with a service directory
holding just that file): Bazaar and `flatpak install` run as the user and ask the helper to deploy into
the system installation, and the helper asks polkit first.

`droidc system-settings` (`system_settings.rs`) answers `org.freedesktop.hostname1`, `timedate1` and
`locale1` there too, from the files the real daemons read (`/etc/hostname`, `/etc/machine-info`,
`os-release`, `/etc/localtime`, `/etc/locale.conf`, `/etc/vconsole.conf`), and writes the same files
when asked. Android owns the clock, the time zone and the running hostname, so those setters are
refused. Each name it finds already owned (a guest with its own systemd) is left alone.

`droidc session-manager` (`session_manager.rs`) answers `org.gnome.SessionManager` on the session bus
in a `gnome-shell` session, which has no `gnome-session` (#68). It is started before the shell as a
watched session service. `Inhibit`/`Uninhibit` keep inhibitors (with `Inhibitor` objects for the
shell's log-out dialog) and publish their flags as `InhibitedActions`, which host-link turns into
`keep-awake`; an inhibitor goes when its caller leaves the bus. `Setenv` (Mutter's `DISPLAY`) updates the
bus's activation environment and the user manager's. `RegisterClient` hands out a path and nothing more.
`Renderer` is `llvmpipe` in a software-rendered session: when it is empty, Settings' About page runs its
GL helper synchronously, without `LIBGL_ALWAYS_SOFTWARE`, and stops responding until it exits (#303).
`Logout` ends the session: the stand-in exits 64 and the supervisor stops the session with status 0.
`Shutdown` and `Reboot` are refused, and `CanShutdown` is false. A real gnome-session keeps the name.

## Sealed launcher spec

`droidc shell-spec --sealed` narrows what the guest sees of droidc's state to its own container (#107).
Unsealed, the whole root is bound at `/run/droidc/root`: every container, the blob store and the trust
policy. Sealed, a named container gets only `containers/<name>`; the default container, whose state is
the root's top level, keeps the root with `containers`, `blobs`, `pulled` and `policy.json` covered by
something empty. Under proot this is not a boundary (same uid, paths only rewritten); it keeps honest
programs and stray writes out. Off by default, and not yet run against a real guest: guest commands
that read the blob store or another container will not find them.
