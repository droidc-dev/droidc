# A systemd stand-in for droidc, shipped as a shim image

> Status, 2026-12-15: this note is the **integration plan**: why droidc has a stand-in for systemd, how
> droidc launches it (the shim image, the binds, the `supervise` hand-over, the `--user-manager`
> switch, retiring cgshim and `cgroups.rs`) and the fake-root allow-list wiring. The engine itself,
> rookery, lives in [droidc-dev/rookery](https://github.com/droidc-dev/rookery), which droidc pins as a
> git dependency (droidc-dev/rookery#28), and its design is there, in
> [`docs/design.md`](https://github.com/droidc-dev/rookery/blob/main/docs/design.md): the unit loader,
> the job engine, lifecycle, process tracking, orphan reaping, the served `systemd1` interface with
> the "Never" list, the differential-test plan and the name. The split is droidc-dev/rookery#27.
> Mentions of `crates/rookery` below are historical.



unit loader. It follows on from
[`docs/systemd-on-proot.md`](../systemd-on-proot.md) (the evaluation, "Option B") and replaces that
note's step 5 ("decide A vs B") with a concrete plan.

Evidence is labelled as in that note: **verified** (read in droidc's code or run here), **cited** (a
source says so, not checked against a binary) or **inferred**.

Guiding rule, in Kepler's words: "We should adhere to existing Linux standards wherever possible, like
XDG and LSB". Here that means: the image's own unit files are the spec of what to run, systemd's
documented D-Bus APIs and protocols are the spec of how, and droidc adds nothing an unmodified client
would have to know about.

## The idea

`droidc supervise` is a fake PID 1 that starts a user session. Instead of growing it one workaround at a
time, droidc gets a **stand-in for systemd itself**: a manager that reads the image's real unit files,
walks the target graph from `default.target` the way systemd does, and serves systemd's public
interfaces (`org.freedesktop.systemd1` on the bus, `sd_notify`, `LISTEN_FDS`) to everything it starts.
Distros already describe their services as units, so when a new service turns up it is started from its
own unit file, not from a new branch in `supervise.rs`.

The stand-in and the other guest-side pieces (cgshim, ifshim, usbshim, procshim, bufshim, the guest droidc) ship as one **shim OCI
image** that the launcher binds into the guest over the paths the bootc image expects. The bootc image
itself stays untouched and verifiable.

## What it replaces (verified, from `main` at ebf6715)

Today the guest has no system manager at all and a real `systemd --user` that only runs through an
`LD_PRELOAD` shim. Each item below is a workaround in droidc's code for something a system manager
would do from the image's units:

| Workaround today | Where | What a stand-in does instead |
| --- | --- | --- |
| Hand-written system bus config; only `org.freedesktop.Flatpak.SystemHelper` is activatable, with `User=` and `SystemdService=` stripped from a copy of its `.service` file | `supervise.rs` `system_bus_config`, `SYSTEM_ACTIVATABLE` | The image's `dbus.service` (system) runs as a unit; `SystemdService=` activation goes to the stand-in's `systemd1`, as on any host |
| No system units run at all; system services are started one by one (`droidc login1`, `droidc polkit`) | `supervise.rs` `start_system_services`, `start_standin` | System units run from `/usr/lib/systemd/system`; droidc's stand-ins become ordinary units the shim image ships |
| No `systemd-tmpfiles-setup`: the keeper runs the image's `systemd-tmpfiles --create --boot --prefix=/var` at start, without root on the image's `tmpfiles.d` with owners set to `-` (#48); no `systemd-sysusers` | `boot.rs` `apply_tmpfiles`, `rookery::tmpfiles` | `systemd-tmpfiles-setup.service` and `systemd-sysusers.service` run from their own units, using the image's own binaries |
| No first boot: Flatpak never adds the image's `remotes.d` (Flathub) to the system installation (#11) | `boot.rs` `start_flatpak_remotes` runs `flatpak remotes --system` once the system helper can be reached, and Flatpak applies them itself | First-boot units such as `flatpak-preinstall.service` run as units |
| No `hostname1`, `timedate1`, `locale1` (#51) | not done | The image's `systemd-hostnamed` and friends are bus-activated units; whether they run as the app uid is to be tried (inferred) |
| Journal sockets bound by droidc, everything dropped; `journalctl` empty (#50) | `journal.rs` | The image's own `systemd-journald` runs as a unit, so `journalctl` reads real journal files. droidc's socket stand-in stays only as the fallback when journald won't start, so logs are never dropped silently |
| `XDG_SESSION_ID=1`, `XDG_SEAT=seat0`, `XDG_SESSION_CLASS=user` set by hand before the buses start | `supervise.rs` `start_user_services` | login1 creates the session and the user manager gets it from `user@.service`, as pam_systemd does |
| A cgroup2 filesystem faked by `LD_PRELOAD`: `statfs` magic, `/proc/<pid>/cgroup`, `cgroup.*` files on `mkdir`, `DT_LNK` to `DT_UNKNOWN`, `PR_SET_SECUREBITS` and seccomp reported as done, `/proc/self/fd` exec, `POSIX_SPAWN_SETCGROUP`, `creat()` | `crates/cgshim` | Not needed: the stand-in never uses cgroups (only if it also runs the user instance, see "Two instances") |
| `/proc` polled every 200 ms to fake membership, `populated` and `cgroup.kill`; ~300 ms a tick under proot, so double-forked daemons sometimes escape | `cgroups.rs` | Process tracking is the manager's own: subreaper, `pidfd`s, `INVOCATION_ID` for strays (same idea, no fake filesystem in between) |
| `dbus.service` and `dbus-broker.service` aliased to `dbus-daemon.service`, plus drop-ins that run `dbus-daemon` under either name, because `dbus-broker-launch` exits `ENOENT` or `ENOMEDIUM` (#173) | `supervise.rs` `prefer_dbus_daemon` | Unchanged at first (the cause is still unknown); with a stand-in `systemd1` on the bus, dbus-broker's activation path at least has someone to call |
| `droidc-graphical-session.target` written into `$XDG_RUNTIME_DIR` at start | `supervise.rs` `write_graphical_target` | Shipped as a unit in the shim image |
| Stale manager state cleared, preload probed and retried (the shim sometimes fails to map on the emulator) | `supervise.rs` `clear_stale_manager_state`, `probe_preload`, `shim_mapped` | Gone with the shim, for the instance the stand-in runs |

What it does **not** replace, so the whack-a-mole doesn't vanish entirely:

- Stand-ins for hardware Android owns: login1's seat, UPower, NetworkManager connectivity, and the
  planned ones (#79-#83, #85, #96, #101). They still need code, but they become units in the shim image
  instead of children hard-wired into `supervise`.
- The PipeWire masking (#66): its cause is PipeWire's Flatpak check reading `/proc/<pid>/root`, not
  systemd. A drop-in in the shim image can carry the environment PipeWire needs instead of masking.
- `sudo`/`su`/`pkexec`/`bwrap` and ifshim: unrelated to service management.
- dbus-broker's `ENOENT`: still to be chased.

## Two instances

systemd runs as two managers: the system instance (PID 1) and one user instance per user
(`user@UID.service`). They are the same program and the same unit logic with different search paths
(cited, `systemd(1)`, `systemd.unit(5)`).

- **System instance: build it.** Nothing runs here today, and real systemd can't, because it insists on
  being PID 1 with real cgroups and mounts (verified in the earlier note). This is where the stand-in
  closes the most gaps (#48, #50, #51, the system bus).
- **User instance: real `systemd --user` on cgshim works today** (verified: Selkie's Emulator GUI job runs
  Bluefin LTS's GNOME 50 under it and passes). The stand-in can run the user instance too, which is what
  retires cgshim and `cgroups.rs`.

Decided: one engine, both instances, like systemd. Ship the system instance first. Make the user
manager selectable (`--user-manager=systemd|droidc`, keeping today's `--systemd` for the real one), and
flip the default once the stand-in passes the same Emulator GUI job and the tablet. That keeps a working
session on `main` the whole way.

## What the stand-in serves

`org.freedesktop.systemd1` (both instances), with the Manager, Unit, Service, Scope, Target and Job
objects, `/run/systemd/private`, and the list of what clients actually call, is the engine's and is
specified in rookery's
[`docs/design.md`](https://github.com/droidc-dev/rookery/blob/main/docs/design.md#what-the-stand-in-serves).
The earlier note's tracing plan holds there too: the trace of a real GNOME login in a VM is the test.

If it is served faithfully, the image's own `systemctl`, `systemd-run`, `busctl` and `loginctl` work
unmodified, because they are D-Bus clients. So the shim image should **not** replace them; that would
be one more thing to keep in step with systemd.

### `org.freedesktop.login1` (system instance)

`droidc login1` already serves one seat, one session and one user (`login1.rs`), including the
extended session list (`ListSessionsEx`). `ListInhibitors` is empty because `Inhibit` hands out a
compatibility fd without taking an active lock. Session termination, linger changes and device
management are unsupported. The stand-in moves into the manager or stays a separate unit; either
way it will start `user@UID.service` for the session's user, as logind does.

sd-bus clients (`systemctl`, `loginctl`, `hostnamectl` and the other `*ctl` tools) read properties
with `org.freedesktop.DBus.Properties.GetAll("")`, which the D-Bus specification defines as "every
interface". zbus's own `Properties` rejects the empty name, so every stand-in covers its objects
with `dbus_properties::cover` (or serves later ones through `dbus_properties::at`) before claiming its
name; that replaces `Properties` with one that merges the object's interfaces for an empty name and
answers a named one as zbus does (#233). The
`systemd1` objects must be served the same way.

### Which target, and how droidc adjusts it

The stand-in reaches the image's own `default.target` (`graphical.target` on Bluefin), as systemd does.
Units that can't run here are not edited in the image; droidc changes them only through the standard
override points (cited, `systemd.unit(5)`):

- **Drop-ins** (`<unit>.d/*.conf`) shipped in the shim image under `/usr/lib/droidc/units/system` and
  `/usr/lib/droidc/units/user`, for units that need a different environment, ordering or `ExecStart`
  here. Example: the PipeWire environment from #66 instead of a mask.
- **Masks** (`/dev/null` symlinks) and per-start drop-ins written to `/run/systemd/system` and
  `/run/systemd/user` at start, for units that must not run at all (GDM, whose job droidc's session
  already does; hardware services with no hardware). Many hardware units already skip themselves through
  `ConditionVirtualization=` once the stand-in answers `container` (inferred; the inventory will show
  how many).

The shim image's list of drop-ins and masks is the record of everything droidc changes about an image's
boot, in one reviewable place.

## The shim image

The guest pieces droidc brings become one OCI artifact, bound in at launch.

### What it contains and where it binds

| Path in the guest | What | Today |
| --- | --- | --- |
| `/usr/lib/systemd/systemd` and `/usr/sbin/init` | the stand-in (system instance; the user instance too once selected, since `user@.service` runs `/usr/lib/systemd/systemd --user`) | not bound |
| `/usr/bin/droidc` | the guest droidc | bound by the launcher (`libdroidc-guest.so`) |
| `/usr/bin/sudo`, `/usr/bin/su`, `/usr/bin/pkexec`, `/usr/bin/bwrap` | droidc by `argv[0]` | bound by the launcher (the shell spec's `shims`) |
| `/usr/lib/droidc/` | `cgshim.so` (while the real user manager is used), `ifshim.so`, `usbshim.so`, `procshim.so`, `bufshim.so` | provided by Selkie |
| `/usr/lib/droidc/units/system`, `/usr/lib/droidc/units/user` | droidc's own units: login1, polkit, upower, network stand-ins, `droidc-graphical-session.target`, drop-ins for image units that need different environment here | generated at runtime or hard-wired |
| `/run/systemd/system`, `/run/systemd/user` | runtime drop-ins and masks the stand-in writes at start | written into `$XDG_RUNTIME_DIR/systemd/user` |

The image's `systemctl`, `loginctl`, `busctl`, `systemd-run`, `systemd-tmpfiles` and `systemd-sysusers`
stay the image's own (see above). This differs from the first sketch, which bound over `systemctl` and
`loginctl` too: they are D-Bus clients, and serving the API is the standard way to make them work.

Units in the shim image reach the manager through the standard search path, not by writing into the
image's `/usr`: the stand-in adds `/usr/lib/droidc/units/*` to its path the way systemd honours
`$SYSTEMD_UNIT_PATH` (cited, `systemd.unit(5)`; a trailing `:` keeps the defaults). Overrides of image
units are drop-ins in `/run/systemd/*`, which outranks `/usr/lib` (cited, same page).

### No overlayfs: binds only

Without user namespaces there is no overlayfs and no merged layer (verified for Android apps in the
earlier note). Shims are proot (or bwrap) binds of single files and directories. Binds replace binaries
fine, but two artifacts can't both add files to the same directory: a bind over `/usr/share/vulkan/icd.d`
hides the image's own files there.

So every artifact follows one rule: **own a directory under `/usr/lib/droidc/<artifact>/`, bind single
files at standard paths, and reach shared directories through the search paths their loaders already
have.** Each standard already offers one:

- systemd units: the unit search path above.
- D-Bus services: a `<servicedir>` or `<includedir>` in the bus config, or `XDG_DATA_DIRS`
  (`dbus-1/services` is looked up there for the session bus, cited, D-Bus specification).
- Vulkan drivers (#108): `VK_ADD_DRIVER_FILES` adds ICD JSON files on top of the system ones (cited,
  Vulkan loader docs); glvnd EGL: `__EGL_VENDOR_LIBRARY_DIRS` (replaces, so list the image's directory
  too) (cited, libglvnd docs).
- Desktop entries, icons, schemas: `XDG_DATA_DIRS`, per the XDG Base Directory spec.
- Libraries: `RPATH`/`LD_LIBRARY_PATH` scoped to the units that need them, never a global bind over
  `/usr/lib64`.

Where no search path exists, droidc can build a merged view itself at unpack time: a directory under
`/run/droidc/merged/<path>` of symlinks to the image's files plus the artifact's, bound over the image
path. That is a last resort, because it hides later changes the image makes to that directory until the
next start.

### One "layer an artifact into the guest" path

This shape is shared with two other planned artifacts, so droidc gets one mechanism for all three:

- **GPU drivers** (#108): capability annotations pick the artifact; its files land under
  `/usr/lib/droidc/gpu-<id>/` and are reached through the loader variables above.
- **droidc itself** (#126, droidc-dev/Selkie#157): the guest droidc, `cgshim.so` and `ifshim.so` are
  already listed there as part of the engine artifact. The shim image is the guest half of that
  artifact, or the same artifact with a guest layer. Its compatibility annotation should carry the
  emulated systemd interface version, next to the host-link protocol version.
- **The shim image** (this note).

Mechanism (inferred, to be settled in #126): each artifact is an OCI artifact manifest with an
`artifactType` under the droidc-dev namespace, standard `org.opencontainers.image.*` annotations, verified
with the same trust policy as images (#62), unpacked once per digest under `<root>/artifacts/<digest>/`,
and carrying a small `binds.json` (guest path, artifact path, file or directory) plus the environment it
adds. The launcher's shell spec, which already has `shims` and `systemd.binds`, gets those binds and
environment from the artifacts the container uses instead of from code. Artifact binds may only target
paths under `/usr/lib/droidc/`, the explicit init paths, and the four spawner shims, and a clash between
two artifacts on one path is an error at start, not a silent win.

## The engine, and the interface droidc relies on

rookery is the engine: the unit loader, the job engine and lifecycle, process tracking without
cgroups, orphan reaping (decided: a dedicated manager process as subreaper, option A), the served
`systemd1` interface with the "Never" list of unit options that are accepted and ignored, the log of
ignored options, the differential tests against real systemd, and the name. Its design, with its
decisions, is
[`docs/design.md`](https://github.com/droidc-dev/rookery/blob/main/docs/design.md); engine issues
live in [droidc-dev/rookery](https://github.com/droidc-dev/rookery/issues).

What droidc relies on:

- **A pinned git dependency.** `crates/droidc/Cargo.toml` names rookery by `rev`; Renovate proposes
  the bumps, and a rookery change reaches droidc only when the pin moves (README, "Working on rookery
  alongside droidc").
- **The public API pinned by rookery's `crates/rookery/tests/api.rs`.** That test is a contract with
  droidc: it asserts the signatures droidc calls today, namely
  `rookery::tmpfiles::merged_config(&Path, bool) -> String` (`boot.rs`), the types
  `rookery::paths::{Scope, SearchPath, UserDirs}` with `SearchPath::new`, `SearchPath::from_dirs` and
  `UserDirs::from_env`, and `rookery::loader::{Loader, LoadedUnit}` with `Loader::new`,
  `Loader::load_str`, `LoadedUnit::fragment` and `LoadedUnit::words` (`gsd.rs`), with
  `rookery::name::NameError` as the error. A change that has to edit that test is a breaking one,
  landed together with the droidc change and the `rev` bump. When droidc starts calling more of
  rookery (the manager, `systemd1`), the call goes into `tests/api.rs` in the same change.
- **A nightly and on-demand check.** rookery's `droidc` workflow builds droidc's `main` against
  rookery's checkout and runs `cargo test -p droidc --lib`; a rookery PR that touches that API carries
  the `test-droidc` label.
- **Behaviour, once wired.** The unit search path (with `$SYSTEMD_UNIT_PATH` honoured), the standard
  override points, and the systemd interfaces named above are what the launcher in this note
  assumes. Until the wiring lands, droidc uses only the `tmpfiles.d` merge and the unit loader; the
  system units still start one by one from `supervise`.

## Plan

Step 1 (the inventory, `measure-bluefin.yml`) runs in droidc and feeds the engine; steps 2 and 3 are the
engine's, and rookery's "Plan (engine steps)" lists them. Step 4 is both: the engine serves `systemd1`,
and droidc runs it in place of `start_system_services`. Steps 5 and 6 are droidc's.

1. Inventory the image (the earlier note's step 2, `measure-bluefin.yml`): every unit in the default and
   graphical targets with its options, so the phase 1 list is checked, not guessed. Record the
   `systemd1`/`login1` traces of a real GNOME login in a VM.
2. New crate: unit loader (search path, drop-ins, templates, specifiers, conditions), with tests against
   the inventory's real units. Log ignored options from the start.
3. Job engine and process supervision (types, dependencies, ordering, transactions, restart, notify),
   tested on Linux CI, then differentially against real systemd in a container.
4. `systemd1` on the system bus, plus `/run/systemd/private`. Run it as the system instance in place of
   `start_system_services`, with login1, polkit and the host-link stand-ins as units, and the image's
   `systemd-journald` (on the fake-root allow-list). Closes #48 and #50, and likely #51.
5. Shim image: build it in droidc's release, bind it through the shell spec's existing lists, then move
   those lists to the shared artifact path when #126 lands.
6. User instance: run the stand-in as `user@.service`, add socket activation, pass the Emulator GUI job
   and the tablet with it, then make it the default and retire cgshim and `cgroups.rs`.

## Decisions

Settled by Kepler on 2026-11-28, answering this note's open questions. The decisions about how droidc
runs and adjusts the stand-in are kept here; the full list, with the engine decisions (5, crate, and 6,
name) and the later one on orphan reaping, is in rookery's
[`docs/design.md`](https://github.com/droidc-dev/rookery/blob/main/docs/design.md#decisions).

1. **User instance later.** The system instance comes first; the user manager is selectable and its
   default flips after the Emulator GUI job and the tablet pass with the stand-in.
2. **System units that want root** run as the app uid by default. A short allow-list of units runs under
   proot's fake root through the spawner (`spawn.rs`), starting with `systemd-journald`,
   `systemd-tmpfiles-setup` and `systemd-sysusers`. Anything else that needs a real `User=` is skipped
   and logged.
3. **Target:** the image's `default.target`, adjusted only with drop-ins and masks (see "Which target,
   and how droidc adjusts it").
4. **Journal:** the image's real `systemd-journald`. Phase 1 starts it as a plain service (it opens its
   own sockets when none are passed, inferred, to check in step 4); socket activation comes with the
   other `.socket` work. droidc's socket stand-in remains the fallback.
5. **Crate:** moved to rookery, see its Decisions.
6. **Name:** moved to rookery, see its Decisions.

## Sources

- [`docs/systemd-on-proot.md`](../systemd-on-proot.md), and its sources
- `systemd.unit(5)` (the unit search path, `$SYSTEMD_UNIT_PATH`, drop-ins and masks)
- rookery's [`docs/design.md`](https://github.com/droidc-dev/rookery/blob/main/docs/design.md), for the
  engine's sources
- [D-Bus Specification](https://dbus.freedesktop.org/doc/dbus-specification.html)
- [Vulkan loader: driver interface](https://github.com/KhronosGroup/Vulkan-Loader/blob/main/docs/LoaderDriverInterface.md),
  [libglvnd EGL ICD loading](https://gitlab.freedesktop.org/glvnd/libglvnd/-/blob/master/src/EGL/icd_enumeration.md)
- [XDG Base Directory Specification](https://specifications.freedesktop.org/basedir-spec/latest/)
