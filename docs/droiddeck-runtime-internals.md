# DroidDeck runtime internals

Phase 0 recon for droidc: how DroidDeck builds, ships, installs, updates and runs its Linux runtime,
and what that means for running generic bootc images.

Read at [Droid-Deck/DroidDeck@6fe7b4e](https://github.com/Droid-Deck/DroidDeck/tree/6fe7b4ec1109169c71c10b77c648eb649ee97423)
(2026-11-16). Paths below are relative to that tree. DroidDeck is GPL-3.0; droidc is MIT, so this
note records design, not code to copy.

## Summary

- The runtime is a plain rootfs tarball (Ubuntu 26.04 arm64), not an OCI image. Hardware support is
  **baked into it**: a rebuilt Mesa, a patched KWin and DD-Turnip replace Ubuntu's own packages.
- The app then **writes ~100 more files into the tree** at every session start (shims, preloads,
  gamescope, Vulkan layers). There is no separation between "image" and "hardware layer".
- There is **no systemd**. A 2,000-line bash session script starts dbus, a fake login1/UPower, a
  NetworkManager shim and a bundled PipeWire by hand.
- Updates are staging + rename with crash recovery, but no retained rollback, no `/etc` merge and no
  signature check on device (SHA-256 from a catalog fetched over HTTPS).
- File ownership is **not preserved** at all. Sessions run as the app's own uid; root-only work goes
  to a separate fake-root proot through a socket.

For droidc the big shift is the first two points: a bootc image can't be rebuilt per device, so the
hardware layer has to live outside the image.

## 1. Build

| Step | Where | What happens |
| --- | --- | --- |
| Custom debs | `tools/ubuntu/build-debs.sh`, `.github/workflows/build-ubuntu-runtime.yml` | In an `ubuntu:26.04` container on an arm64 runner: Mesa rebuilt with `-Dfreedreno-kmds=msm,kgsl` (so Turnip/freedreno reach Android's `/dev/kgsl-3d0`) plus KGSL UBWC and Zink patches; KWin rebuilt with nested-desktop patches. Both versioned `+droiddeck`. |
| Base | `tools/ubuntu/build.sh`, `base.env` | Downloads `ubuntu-base-26.04.1-base-arm64.tar.gz`, verifies cdimage's signed `SHA256SUMS` against a pinned key and a pinned hash. |
| Runtime stage | `tools/ubuntu/setup.sh runtime` | Chroot install of `packages-runtime.txt`; local apt repo with the `+droiddeck` debs pinned at 1001 and held; DD-Turnip (`DD_TURNIP_URL`) installed over Ubuntu's `libvulkan_freedreno.so` via `dpkg-divert`; `sudo`/`su` replaced; a `Protected: yes` meta-package (`droiddeck-runtime`) owns DroidDeck's files and diverts any Ubuntu file it replaces. Boot-only packages (kernel, grub, initramfs, plymouth) pinned to -1. |
| Desktop stage | `setup.sh desktop`, `desktop-pack.py` | Kubuntu Plasma installed on top; only the delta is packed (`files.tsv.gz` of added/changed/removed paths plus `originals/`), so the desktop is removable. |
| Publish | workflow, `tools/release/` | `<tag>.tar.zst` and `<tag>-desktop.tar.zst` (zstd -19) released to `Droid-Deck/DroidDeck-Components`; `linuxfs-ubuntu.json` on that repo's `main` names the current release (`version`, `url`, `sha256`, `size`). Published tags are never replaced. |

## 2. Install and update

`app/src/main/java/com/droiddeck/launcher/runtime/LinuxRuntimeInstaller.java`

1. Fetch the catalog from `raw.githubusercontent.com/Droid-Deck/DroidDeck-Components/main/linuxfs-ubuntu.json`.
2. Download the tarball into the cache dir and check its SHA-256 against the catalog. No signature.
3. Extract into `linuxfs.new` with commons-compress (zstd + tar):
   - Ownership, uid/gid, setuid bits and xattrs are dropped; only the executable bit survives.
   - Hard links: `Files.createLink`, and when Android's SELinux denies it, proot's link2symlink
     layout (`.l2s.<name>NNNN` chains), falling back to a copy.
   - Symlinks are created last; entries escaping the root are skipped.
4. Swap: current tree to `linuxfs.old`, carry user paths across by rename, `linuxfs.new` to
   `linuxfs`, then delete `linuxfs.old`. A marker file lets an interrupted swap recover on the next
   start. **The old tree is deleted, so there is no rollback after a successful swap.**
5. User data carried (`RuntimeFileTree.userPaths`): `/root` (the only home), AppImages, added apps
   and Windows components. **`/etc` is not carried**; instead an apt hook
   (`tools/ubuntu/overlay-runtime/usr/share/droiddeck/apt/remember`) records user-added packages,
   sources and keys, and `restore` replays them after an update.
6. `RuntimeAutoUpdate` retries a new catalog release up to 3 times, 10 minutes apart; per the 0.6.9
   release notes, updates never run during a game or desktop session.

## 3. Launch

`LinuxRuntime.java`, `RootSpawner.kt`, `tools/proot/`

- proot is Termux's `4dba3afb` plus 30 patches (`tools/proot/PATCHES.md`), shipped as an add-on
  pack (`libproot.so` run by Android's linker). Notable patches: seccomp filtering by argument to cut
  stops, `clone3` handling, `/proc/self` thread-group fixes, hard-link and exec-stack denials turned
  into errors that Flatpak/ostree/ld.so fall back from, and an in-process path fast path.
- Normal sessions: `proot --kill-on-exit --kernel-release=… -i <app uid>:<app uid> -r linuxfs -w /root`.
  The guest runs as the app's uid, not fake root.
- Root work: `sudo`, `su`, `pkexec` and apt are shims that call `droiddeck-root`, which asks the app
  over an abstract socket to run the command in a second proot with `-0 --link2symlink`
  (fake root, hard-link emulation). PackageKit and polkit are started the same way.
- Binds: `/dev`, `/proc`, `/sys`, the app's files/cache dirs, external storage, a tmpfs-like
  `/dev/shm`, system fonts; an empty dir over `/sys/fs/selinux`; and fake `/proc` files
  (`stat`, `version`, `loadavg`, `uptime`, `vmstat`, `cap_last_cap`, PCI devices…) from
  `tools/ubuntu/proc` where Android hides the real ones.

## 4. The integration layer written into the tree

`app/src/main/java/com/droiddeck/launcher/session/SessionFiles.kt`, `stage()`

At every session start the APK copies its assets into the rootfs, tracked by a ledger keyed on the
APK identity: about 100 fixed entries (84 of them `droiddeck-*` scripts and libraries, mostly in
`/usr/local/bin`), `LD_PRELOAD` libraries
(`libblsession.so`, `libfakeinput.so`, `libblfastpath.so`…), a patched `gamescope`, gamescope's WSI
layer, implicit Vulkan layers (GPU load, VRAM cap, VR, Mali compat), FEX preloads, mangoapp, and a
PipeWire bundle. It also overrides `systemd-run` with a shim. Several files land under `/usr/lib`
and `/usr/share/vulkan`, not only `/usr/local`.

## 5. Session services (no systemd)

`tools/linuxfs/overlay/usr/local/bin/`

| Need | DroidDeck's answer |
| --- | --- |
| Init | `droiddeck-session` (2,084 lines of bash) as the session root, launched by the app. |
| System bus | `dbus-daemon --config-file=/usr/local/share/droiddeck/system-bus.conf`. |
| Session bus | `dbus-daemon --session` on `$XDG_RUNTIME_DIR/bus`. |
| logind / UPower | `droiddeck-login1`, a Python/Gio service exposing just `Suspend`, `CanSuspend`, `PrepareForSleep` and UPower battery, wired to Android pause/resume. |
| Network | `droiddeck-netmanager`, a NetworkManager stand-in. |
| PipeWire | `droiddeck-pipewire`: unpacks DroidDeck's own PipeWire build, starts `pipewire` and `wireplumber --profile video-only` with `LD_LIBRARY_PATH`, access control off. Audio goes to Android through the DirectAudio PulseAudio sink. |
| `systemd-run --user` | `droiddeck-systemd-run` runs the command directly (fork + setsid). |
| Compositor | An in-app Wayland compositor in C (`app/src/main/cpp/waylandcomp`); gamescope and a patched KWin run nested on it. Desktop compositing is software rendered. |

## Implications for droidc

1. **The hardware layer must move out of the image.** DroidDeck can rebuild Mesa and KWin because it
   owns its distro. Bluefin's Mesa is built without the KGSL kmd, so stock EGL/GBM won't reach
   `/dev/kgsl-3d0`. Vulkan can come from a bind-mounted DD-Turnip plus an ICD JSON, and GL likely
   has to go through the image's Zink on top of it. Buffer sharing with the in-app compositor is the
   unknown to prove first. This is the highest-risk item for Phase 3.
2. **Bind-mount, don't write into deployments.** DroidDeck's ledgered copy into `/usr` would break
   digest verification and swap-by-digest. droidc should present its bundle (shims, preloads,
   gamescope, layers) as proot binds over an otherwise untouched deployment.
3. **Ownership DB may not be needed for v1.** DroidDeck drops ownership entirely and gets by, because
   sessions run as the app uid and package changes go through a fake-root side channel. Bootc images
   are meant to be immutable (users add software via Flatpak and Homebrew, not `dnf`), so droidc can
   skip the metadata DB at first and add it only if a setuid or capability-dependent path matters.
4. **Hard links are the real storage issue.** Android denies them to apps; image layers and any
   ostree/composefs content use them heavily. Unpack must use link2symlink (as DroidDeck does) or
   copy, and should measure the size cost on a Bluefin LTS image.
5. **Updates: keep their crash safety, add what bootc has.** Reuse the staging/marker/rename pattern,
   and add a retained previous deployment, a real 3-way `/etc` merge, and signature verification on
   device. Pull by digest instead of a mutable catalog file.
6. **The supervisor already has a reference implementation.** DroidDeck shows exactly which services
   a session needs without systemd. GNOME will need more than Plasma did (gnome-session, gsd-*,
   more logind surface), so the `systemd --user` spike in Phase 2 matters; if it fails, the shim set
   grows.
7. **proot is reusable as a separate binary.** Their patched proot ships as its own pack and is
   GPL-2; running it as a separate process from MIT droidc is fine. Kotlin installer code is GPL-3
   and should be reimplemented, not copied.

## Open questions this raises

- Can stock Fedora/CentOS Zink on DD-Turnip share buffers with the in-app compositor, or does droidc
  need its own Mesa build in the bundle (and an `LD_LIBRARY_PATH` override)?
- Does the GNOME stack in Bluefin LTS require systemd for session startup? Verify before choosing the
  supervisor design.
- How large does a Bluefin LTS arm64 deployment get after link2symlink conversion?
- Would DroidDeck accept moving its staged files to binds, so both projects share one hardware bundle?

## Addendum: running without proot (0.7.11 and later)

Read at the [0.7.11](https://github.com/Droid-Deck/DroidDeck/tree/0.7.11) and
[0.8.0085](https://github.com/Droid-Deck/DroidDeck/tree/0.8.0085) tags and their pull requests
(2026-12-14), for #124. Section 3 above describes the proot launch, which is now the fallback.

### What changed

- [#2300](https://github.com/Droid-Deck/DroidDeck/pull/2300) added an opt-in **native userland**
  (Performance > "Run without proot (experimental)").
  [#3041](https://github.com/Droid-Deck/DroidDeck/pull/3041) made it the default in 0.7.11.
- Sessions fall back to proot when the native guest isn't in the rootfs. Flatpak runtimes whose
  glibc is older than 2.38 always use proot.
- Steam, Proton and FEX games, the Plasma desktop, the Terminal, Flatpak sandboxes, store installers
  and the root helpers all run without proot or ptrace.

### Mechanism

`tools/nativeguest/` is an `LD_PRELOAD` hook derived from the Apache-2.0
[ssfuisu/cortex](https://github.com/ssfuisu/cortex) hook. It runs in-process, with no ptrace and no
namespaces:

- **Paths.** `DDNATV_BINDS` lists the mounts proot used to make (`/dev/shm`, fake `/proc` files, the
  SD-card library, sysfs stand-ins). Guest paths are mapped into the rootfs, and the mapping is
  reversed wherever the kernel reports a real path: `getcwd()`, `/proc/self/cwd`, fd links,
  `realpath()`. Calls relative to a directory fd are remapped too. glibc functions that use
  internal syscalls (`remove()`, `glob()`, `nftw()`) are wrapped separately.
- **Loader.** Every program is started through the rootfs's own `ld.so`, so the kernel never resolves
  the guest's interpreter path. On first use the app rewrites the image's absolute symlinks to
  relative ones. It also adds absolute RUNPATH directories to `ld.so.conf.d`, because `ld.so`
  opens those itself.
- **Symlinks.** Links that cross a bind are resolved in guest terms before the kernel sees them, for
  example Flatpak's `/run/user/0/wayland-0 -> ../../flatpak/wayland-0`. `..` stops at the guest root,
  as under proot ([#2522](https://github.com/Droid-Deck/DroidDeck/pull/2522)).
- **Identity.** The app uid reads as root everywhere: `getuid()`, passwd lookups,
  `SO_PEERCRED`/`SCM_CREDENTIALS`. The pre-2.33 `__xstat` family reports owners the same way.
  `uname()`/`gethostname()` return the session host name. `DDNATV_PRELOAD` replaces
  `/etc/ld.so.preload`.
- **Other emulation.** POSIX `shm_open`/`shm_unlink`, `/etc/services` lookups and the `res_init`
  aliases.
- **Special cases.** Static Go programs get their own syscall layer (`gosys/`). Wine starts without
  its static preloader, because the preloader opens files with raw syscalls. `BwrapSpawner` starts
  each Flatpak sandbox with the runtime's `ld.so` and the hook over the sandbox's mounts.

### Android's app seccomp filter

On stock Samsung Android 16 and 17, sessions died with SIGSYS (`GUEST_EXIT 159`) about 20 ms after
start. glibc's `ld.so` calls `rseq` and `set_robust_list` before the hook's SIGSYS handler exists,
and Android's app filter traps both.

- **Call-site patching.** `ElfSeccompPatch`, ported from Cortex, rewrites the `svc` call sites for
  `rseq`, `set_robust_list` and `clone3` in the rootfs `ld.so` and libc. The hook's SIGSYS handler
  answers the calls the filter blocks.
- **Spawn file actions.** `posix_spawn_file_actions_addclosefrom_np` becomes per-fd closes. glibc's
  spawn child resets the SIGSYS handler before it would call `close_range`.
- **Re-patching after upgrades.**
  [#4030](https://github.com/Droid-Deck/DroidDeck/pull/4030): upgrading glibc inside a session
  replaced the patched files, and the next exec died. Before every `execve` and `posix_spawn`, the
  hook now compares the loader's and libc's identity (device, inode, size, mtime) with a record. If
  either changed, it re-patches atomically, using raw syscalls only. The check costs a few `stat`s.
- **Testing.** `tools/nativeguest/seccomp-sim.c` applies an Android-style filter, so development
  devices without one reproduce stock behaviour.

Selkie runs under the same kind of filter. On a Samsung SM-X730 the proot process reports
`Seccomp: 2` with one filter.

### Problems they hit

- **Re-entrancy** ([#2560](https://github.com/Droid-Deck/DroidDeck/pull/2560)). Steam deadlocked
  because the hook called a wrapped function (`mkdir`) by name while another preloaded library held
  its own lock. Every wrapper layer needs per-thread re-entrancy guards.
- **Wine drive links** ([#2522](https://github.com/Droid-Deck/DroidDeck/pull/2522)).
  `dosdevices` links stored as rootfs paths, as relative paths, or escaping the root all have to be
  resolved in guest terms.
- **FEX under the native userland** ([#4066](https://github.com/Droid-Deck/DroidDeck/pull/4066),
  [#3895](https://github.com/Droid-Deck/DroidDeck/pull/3895)). `/proc/<pid>/maps` must show guest
  paths, or anti-cheat integrity checks fail. 32-bit Easy Anti-Cheat bootstrappers need handling on
  kernels that refuse to reopen a memfd.

### Measured gains

From the 0.7.11 release notes, against proot:

| Measure | Speed-up / result |
| --- | --- |
| Process launch | 4.2× faster |
| `tar` | 3.6× |
| Recursive listing | 2.6× |
| `find` | 2.4× |
| Python stat walk | 1.4× |
| CPU-only hash | 1.1× |
| Steam start | 8.7 s, against 11–14 s |
| SD-card game cold start (average) | 26 s, against 104 s |

In-game frame rates matched proot with DroidDeck's fast path (#2300: 47–52 fps either way). The gain
is in syscall-heavy work, not GPU-bound frames.

Published x86-64 measurements point the same way. ptrace interception costs about 31 µs per hooked
syscall, SIGSYS-based interception about 1.2 µs, and binary rewriting about 41 ns
([zpoline, USENIX ATC '23](https://www.usenix.org/system/files/atc23-yasukata.pdf);
[lazypoline, DSN '24](https://adriaanjacobs.github.io/files/dsn24lazypoline.pdf)). Those rewriters
are x86-only, so arm64 needs its own `svc` patching, which is what Cortex and DroidDeck do for
selected call sites.

### Implications for droidc

1. **droidc could do the same for a bootc guest.** droidc already preloads shims everywhere
   (`ifshim` and `usbshim` through `/etc/ld.so.preload`), generates `/etc` files and fakes identity.
   A native mode extends that layer; it doesn't need a new one. Cortex is Apache-2.0 and can be built
   on. DroidDeck's `tools/nativeguest/` changes are GPL-3.0 and should be reimplemented, not copied.
2. **It addresses problems proot has today:**
   - `openat2` resolve flags (Selkie#198), which block FEX (#115);
   - a guest's own seccomp filter stacking on proot's syscall translation (Selkie#355: Firefox tabs
     crash);
   - `uname` (Selkie#351);
   - Flatpak instance identity through `/proc/<pid>/root` (#344), which would need a
     `BwrapSpawner`-style launch.
3. **A bootc image is less controlled than DroidDeck's runtime.** Arbitrary packages, static
   binaries, raw-syscall programs and glibc changes from `bootc upgrade` all have to keep working.
   proot should stay as a fallback, chosen per image or per program, as DroidDeck does.
4. **Unit and cgroup faking is needed in either mode.** rookery (#129) owning units, and a consistent
   `/proc/self/cgroup`, are needed whatever the execution mechanism. An example is gnome-shell's own
   unit lookup, which broke Xwayland (#342) until `procshim` answered for the hidden process 1.
5. **Suggested first step:** a flag-gated prototype with four parts:
   - the loader/libc call-site patcher;
   - a SIGSYS handler for the calls Android's filter blocks;
   - a `seccomp-sim`-style test harness;
   - measurements against proot on a tablet: process launch, a `dnf` transaction, GNOME session
     start.
