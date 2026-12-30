# Alternatives to proot for droidc guests

Proposal, 2026-12-27. Covers droidc, Selkie and rookery. Follows up
[droidc#124](https://github.com/droidc-dev/droidc/issues/124) and the addendum in
[`droiddeck-runtime-internals.md`](droiddeck-runtime-internals.md).

> **Status.** Phase 1 is built: the launcher is `crates/droidc-launch`, with `crates/elfpatch` and
> `crates/guesthook`, behind `shell-spec --launcher direct`. What was built, where it departs from
> this proposal and what it does not do are in [`design/direct-launcher.md`](design/direct-launcher.md).
> The spike sources named below as `spikes/...` were throwaway and are not in this repository. The
> two tools that generate the Android allowlists are in `tools/`, the lists themselves in
> `crates/droidc-launch/tests/allowlists/`, and the spikes' checks are now that crate's tests.

Evidence labels, as in `systemd-on-proot.md`: **verified** (read in a primary source or run for this
note), **cited** (a source says so; not checked here), **inferred**. The spikes ran on x86_64 Linux,
inside a real app on the Android emulator (Android 14 and 16) and on an arm64 kernel under the filter
bionic builds for arm64 apps. Android 17 was covered by reading the filter out of its system image
and by a run on its 16 KB-page kernel. Nothing ran on a physical device; section 7 says what that
leaves.

## 1. Recommendation

1. **Build a "direct run" launcher as a second launcher kind next to proot, and keep proot.** Direct
   run means the in-process design that Cortex and DroidDeck ship: a launcher in `nativeLibraryDir`
   that maps the guest's `ld.so` itself, a preloaded hook that maps paths and identity, a SIGSYS
   handler for the calls Android's app filter traps, and patched copies of `ld.so` and `libc`.
2. **Do not patch the deployment.** The patched loader and libc can live in a side cache that the
   launcher puts ahead of the image's library path (S4, and inside an Android app and on arm64 in S9
   and S10). The deployment stays byte-identical to its digest, which DroidDeck's in-place patching
   cannot offer.
3. **Choose the launcher per container, with a per-program fallback to proot.** proot remains the
   launcher for static and Go programs the patcher cannot handle, musl and pre-2.36 glibc guests,
   32-bit guests and the x86_64 emulator, until each has its own answer.
4. **Reject the other candidates** for now: seccomp user notification (no faster than ptrace, spike
   S1), user namespaces (not in GKI kernels), AVF (not open to third-party apps), gVisor and UML (need
   namespaces or are not on arm64), Syscall User Dispatch (not on arm64), QEMU without KVM (too slow).
5. **Start phase 1.** The questions that could have changed this recommendation are closed
   (section 7). What only a physical device can add is listed there as acceptance tests for phase 1,
   and proot is the answer to each failure.

The case for direct run rests on three things: about 17 times less cost per intercepted call (S1),
a class of open bugs that only exist because a tracer rewrites calls (section 3, class A), and working
`strace`/`gdb` inside the guest. The case against is reach: a preloaded hook does not see static
binaries, Go's raw system calls or glibc's internal callers. On Bluefin LTS arm64 that is 28 of 1,821
executables (S6), and it is the reason proot has to stay.

The spikes also changed the design in eight places. They are listed at the end of section 6.

## 2. What proot does for droidc today

Any replacement has to take over every row, or leave it with proot.

| Job | How proot does it today | Source |
| --- | --- | --- |
| Guest root and binds | Rewrites path arguments at each traced call; about 30 binds per session | `ProotCommandBuilder.prootArgs` |
| Starting programs | `libproot-loader.so` in `nativeLibraryDir` maps the program; Android refuses `exec` from app storage for API 29+ | Selkie#157, `third_party/proot/README.md` |
| Identity | `-i uid:gid` for sessions, `-0` fake root for the spawner | Selkie#9 |
| Hard links | `--link2symlink`, with `st_nlink` fixed up for `stat` and `statx` | patch 0006, Selkie#72, #168 |
| Calls Android's filter traps | proot's SIGSYS path re-issues or emulates `openat2`, `creat`, `statx` | patches 0001–0003, 0009, 0011 |
| Kernel views | `/proc/<pid>/root`, `/proc/<pid>/status` TracerPid, mountinfo, `uname` node name | patches 0004, 0007, 0012 |
| Netlink | Emulates `NETLINK_ROUTE` dumps and a silent uevent socket | patches 0005, 0022 |
| Input devices | Plays `/dev/input/eventN` from a socket for game controllers | patch 0010 |
| System V IPC | `--sysvipc`; Android kernels have none | patches 0012, 0013, 0015–0017 |
| Unix socket paths | Translates `bind`, `connect`, `sendto`, `sendmsg` addresses | patch 0021 |
| New mount API | Answers `ENOSYS` so Flatpak falls back | DroidDeck 0010, Selkie 0008 |
| Diagnostics | `PROOT_FAIL_LOG` | patches 0014, 0018–0020 |
| Lifetime | `--kill-on-exit` | Selkie#357 |
| Root and bwrap | sudo and bwrap shims ask the spawn server for a second proot | `design-mvp.md`, droidc#11 |

Selkie builds Termux proot `4dba3afb` with 28 DroidDeck patches and 22 of its own (**verified**,
`third_party/proot/`). Each patch is a fork to carry, and they are tested on the x86_64 host build,
not the arm64 binary that ships (Selkie#351, #323).

## 3. What the trackers say

Read 2026-12-27: droidc has 165 issues, 47 proot-related; Selkie 159, 31 direct and 13 peripheral;
rookery 53, 2 explicit and 7 contextual. No issue decides to replace proot. droidc#124 is the only one
about it. The four classes below matter because the alternatives treat them differently. Appendix A
lists every issue.

### A. Caused by tracing from another process

These exist because a second process rewrites the guest's calls. An in-process design removes the
cause; a better tracer does not.

| Issue | Problem | Under direct run |
| --- | --- | --- |
| Selkie#355 (P1), droidc#344 (P1) | A guest's own seccomp filter sees the calls proot substitutes, so Firefox content processes die; Chromium is expected to | No substituted calls. The guest filter and its SIGSYS handler must chain with ours (device spike D5) |
| Selkie#340, #346 | On ARM, x0 is both first argument and result, so proot's exit handler corrupts a trapped call | No exit handlers |
| Selkie#357 (P2) | If proot is killed, guest processes keep running with Android's `/` as root | No tracer to lose. The hook is in every process |
| Selkie#312 | proot `!` bind stubs survive an unclean exit | No bind stubs |
| Selkie#226 | `strace` inside the guest is partly unsupported | `strace` and `gdb` attach normally |
| droidc#348 (P2), #381 | Keeper burns 7–8% of a core; every `/proc` read is a stop. gnome-system-monitor never opens | `/proc` reads cost a function call |
| rookery#1, #19, `systemd-on-proot.md` | A cgroup tick takes about 300 ms, so short-lived orphans escape their unit | Same, by cost |
| droidc#173 | `dbus-broker-launch` fails under proot; cause never found | Unknown. Worth retesting |

### B. Kernel views to fake under any mechanism

| Issue | Problem | Note |
| --- | --- | --- |
| droidc#342 (P1), #114, #303 | `/proc/<pid>/cgroup` is Android's and process 1's is hidden, so gnome-shell's unit lookup failed and X11 clients hung | `procshim` answers for process 1, and X11 works. The shell is still in no unit, which needs rookery (droidc#129) |
| droidc#344 (P1), Selkie#176, droidc#175 | `/proc/<pid>/root` must name the guest root, and a Flatpak's sandbox root | Hook maps it in the reader. Flatpak needs a `BwrapSpawner`-style launch |
| Selkie#353, #10, #15, #351, #69 | `/proc/mounts`, `/proc/version`, `/proc/sys`, `uname` disagree with each other | Same binds as today; `uname` becomes a wrapper. Raw-syscall callers see the host value |
| droidc#139, #50, #157 | cgroup shim races, first-boot units | Unchanged. rookery work |

### C. Android's floor

Nothing here is proot's fault, and no rootless design removes it.

| Issue | Restriction |
| --- | --- |
| droidc#10, #11, #107, #291, #13, #140, #329 | No user, mount or PID namespaces: no podman, no real bwrap, no read-only `/usr`, containers see each other |
| Selkie#14, #356, droidc#147, #150 | Netlink route, uevent and audit sockets denied |
| droidc#343, #341, #190, Selkie#168, #72 | No hard links in app storage |
| Selkie#157, #233, #229, #232 | No `exec` from writable storage; Play forbids downloaded code |
| Selkie#172, #328, droidc#112 | Background cpuset, phantom process killer, no freezer |
| Selkie#173, droidc#73, #115 | No `/dev/fuse`, `tun`, DRM nodes, `binfmt_misc` |
| Selkie#9, #236, droidc#47, #333, #334 | No setuid; root goes through the spawner |

### D. Limits of preloading, already met

These are the warnings for a hook-based design, from droidc's own shims.

| Issue | Lesson |
| --- | --- |
| droidc#237, Selkie#293 | `env -i`, sshd, cron and setuid programs drop `LD_PRELOAD`; static and Go programs never load it |
| droidc#221 | An `open` hook that allocated during allocator start-up aborted every Bun binary |
| Selkie#14, #352 | The maintainers chose a proot patch over a preload twice, because of static binaries |
| droidc#116 | The shims are glibc-only; musl guests are left out |
| DroidDeck#2560 | A hook that called a wrapped function while another library held a lock deadlocked Steam |

## 4. Constraints on every candidate

- **App seccomp filter** (**verified**: built from bionic's `SYSCALLS.TXT` and `SECCOMP_*.TXT` at
  the Android 14, 15 and 16 release tags by `spikes/tools/bionic-allowlist.py`, checked against a
  real app process on Android 14 and 16 in S9, and read out of an Android 17 system image in S11).
  It is an allowlist; anything else gets SIGSYS.
  - On arm64 it traps 103 of the 317 calls the kernel headers name on Android 14, 101 on Android 15
    and 98 on Android 16.
  - Trapped on every version: `rseq`, `set_robust_list`, `accept` (which arm64 glibc's `accept()`
    uses), `io_uring_*`, `futex_waitv`, System V IPC, POSIX message queues, `chroot`, `mount`,
    `setgroups` and the `set*id` family except `setresuid`.
  - `clone3` and `epoll_pwait2` are trapped on Android 14 and allowed from 15. `landlock_*` is
    allowed from 16. `openat2`, `faccessat2` and `fchmodat2` are trapped up to 16 and allowed on 17.
  - Allowed: `seccomp`, `ptrace`, `process_vm_*`, `pidfd_*`, `memfd_create`, `unshare`, `setns`.
  - On x86_64 it also traps the old calls bionic never makes (`poll`, `access`, `pipe`, `dup2`,
    `unlink`, `fork`), which x86_64 glibc still does.
- **Forced SIGSYS.** A trapped call made while SIGSYS is blocked kills the process whatever handler
  exists (**verified**, S3, S9, S10). glibc blocks all signals around thread creation, and newer
  glibc around `fork`. Programs block it too: GNU `sort` around `unlink`, servers in worker threads.
- **No namespaces.** `gki_defconfig` for android14-6.1, android15-6.6 and android16-6.12 has no
  `CONFIG_USER_NS` and disables `CONFIG_PID_NS` (**cited**, read by the research pass). droidc's own
  probe reports `user_namespaces: false` on device (droidc#10). In an app on the Android 14 and 16
  emulators, and in the shell on Android 17, `unshare(CLONE_NEWUSER)` returns `EINVAL`
  (**verified**, S9, S14).
- **Exec.** Programs start through a `lib*.so` in `nativeLibraryDir` that maps the real ELF. proot,
  Cortex and DroidDeck all do this. In an app, `execve` of a file in app storage fails with `EACCES`;
  mapping the same file executable works, and so does making a page writable and executable again
  (**verified**, S9).
- **Cached-app freezer.** Android freezes every process of an app that has left the foreground
  (**verified**, S9: the test harness appeared to hang until it stayed in the foreground;
  `cgroup.freeze` read 1). This applies to any launcher. Selkie's session service has to hold it off.
- **Phantom processes.** A device-wide limit of 32 child processes unless the user turns monitoring
  off; Selkie already checks (`PhantomProcessCheck`).
- **Android 17** adds per-app memory limits and, for targetSdk 37, read-only files for
  `System.load()`. Neither page mentions ptrace, seccomp or exec changes (**cited**,
  developer.android.com behaviour-change pages).
- **Licences.** droidc is MIT. Cortex is Apache-2.0. DroidDeck is GPL-3.0: record its design, do not
  copy its code. proot is GPL-2 and runs as a separate program.

## 5. The candidates

### 5.1 Keep proot and improve it

Rebase on current Termux proot, which now emulates `openat2` including `RESOLVE_IN_ROOT`
(**cited**, termux/proot `60df4f2`), and turn on DroidDeck's fast path: a trampoline page the filter
allows by address, so common path calls skip the tracer (their patches 0014 and 0025; `stat` 25 µs to
0.6 µs, **cited**). Selkie does not set `PROOT_FASTPATH` today.

- **For:** no new architecture. Covers static, Go and musl programs. Upstream is active.
- **Against:** class A stays. Every stop still costs 6–60 µs on arm64 (**cited**, DroidDeck) and
  24–46 µs in spike S1. 50 patches to carry, with x86_64 and arm64 diverging. The fast path maps its
  stub above 4 GiB and cannot serve 32-bit guests.
- **Verdict:** keep as the fallback launcher. Rebase regardless; it retires Selkie patches 0001, 0003
  and 0011.

### 5.2 A Rust proot

`proot-me/proot-rs` is GPL-3.0 and was last pushed in June 2026. `localdesktop/proot-rs` is three days
old, arm64-only and GPL-3.0-or-later; its author reports file lookup at 20 µs against 360 µs for
Termux proot (**cited**, unverified).

- **For:** Rust, which the project prefers for native code.
- **Against:** still ptrace, so class A stays. None of Selkie's 22 patches exist there.
- **Verdict:** no.

### 5.3 Direct run (in-process hook)

No tracer and no namespaces. Four parts:

1. **Launcher**, in `nativeLibraryDir`. Maps the guest `ld.so`, builds the process stack and jumps to
   it, passing the library path and the preload list on the loader's command line.
2. **Hook**, a preloaded library. Maps guest paths to the rootfs and binds, reverses the mapping where
   the kernel reports paths, reports the guest identity, and sends every `exec` and `posix_spawn`
   back through the launcher. It also owns the SIGSYS handler slot and keeps SIGSYS unblocked (S13).
3. **SIGSYS handler.** Answers what the filter traps: `ENOSYS` where glibc falls back, emulation
   where it does not (`openat2`, `accept`).
4. **Call-site patcher.** Rewrites the `rseq`, `set_robust_list` and `clone3` call sites in `ld.so`
   and `libc`, and the system-call sites of static and Go programs.

Shipped by Cortex (Apache-2.0, release 1.40.2 on 2026-12-27, an embeddable AAR) and by DroidDeck,
where it has been the default since 0.7.11; the setting to turn it off went in 0.8.0, and proot
remains only as an automatic fallback (**cited**).

- **For:**
  - Cost. An in-process trap is 0.83 µs on arm64 (**cited**) and 1.3 µs in S1, against 24 µs for one
    ptrace stop. Cortex reports `stat` +3% and open-read-close +8% over native (**cited**).
    DroidDeck reports process launch 4.2 times faster than proot, `find` 2.4 times, and SD-card game
    start 26 s against 104 s (**cited**).
  - Removes class A.
  - droidc already has the layer: `ifshim`, `usbshim`, `cgshim`, `bufshim` and generated
    `/etc/ld.so.preload`. Direct run widens it.
  - The launcher can pass `--preload` to `ld.so` itself, so `env -i` no longer drops the shims
    (droidc#237).
  - It runs. The spike launcher, side cache and hook start Fedora 45 programs inside a real app on
    Android 14 and 16, and Bluefin LTS arm64 programs on an arm64 kernel under bionic's arm64
    filter: fork, exec, threads, pipelines, Python `subprocess`, a guest with its own seccomp sandbox
    (S9, S10, S13). Headless Chromium renders a page through them (S13).
- **Against:**
  - Reach. Static programs, Go's runtime, raw `syscall()` callers and glibc's internal callers bypass
    a hook. Each needs patching or a fallback. DroidDeck patches static programs on disk and injects a
    system-call layer into Go binaries; neither works for files with trailing data (AppImages).
  - glibc coupling. The patcher matches instruction encodings, and a glibc update inside the guest
    replaces patched files (DroidDeck#4030). A side cache keyed by file digest avoids the second
    half (S4).
  - A hook must be free of allocation and re-entrancy (droidc#221, DroidDeck#2560).
  - Field reports. DroidDeck's tracker has open regressions since the switch: `posix_spawn` children
    failing on an Honor device (#3838), guests killed within 77 ms on OnePlus 13 (#4318), Firefox and
    Chrome crashes on a Galaxy S26 Ultra (#4062), and two requests to bring the proot toggle back
    (#4231, #3799) (**cited**).
  - Cortex targets an Ubuntu rootfs with glibc 2.36 or later, builds for arm64 and 32-bit Arm only
    and has no binds in its embedding runtime (**cited**). Its loader search does include Fedora's
    paths (**verified**, read at `50ccea5`).
  - Everything proot emulates in section 2 has to be rebuilt in the hook: System V semaphores,
    evdev, netlink for static callers, link counts.
- **Verdict:** build it, as a second launcher.

### 5.4 Seccomp user notification

A supervisor receives each filtered call on a file descriptor and answers it.

- **For:** no ptrace. `seccomp(2)` is allowed for apps. Opens can be served by injecting a descriptor.
- **Against:**
  - No faster. S1 measured 22 µs per call against 24 µs for a ptrace stop; DroidDeck measured 5.7 µs
    same-core and 43 µs unpinned and called it "the same as ptrace" (**cited**).
  - The supervisor cannot change a call's arguments. `execve`, `chdir` and anything else that must
    run in the caller cannot be redirected without writing the caller's memory.
  - Android's own filter still applies, so trapped calls still need a SIGSYS handler.
  - Needs kernel 5.9 for descriptor injection; kernels 4.14 and 4.19 are still in the field.
- **Verdict:** no. All the rewrite cost of direct run with none of the gain.

### 5.5 General binary rewriting

Replace every `svc` with a branch to a trampoline (ASC-Hook, svc-hook; **cited**, papers not read in
full).

- **For:** tens of nanoseconds per call. Catches raw system calls in the rewritten code.
- **Against:** research code. Misses JIT output. Text pages of files in app storage would need
  rewriting on disk or in memory, and whether Android allows the latter is unverified.
- **Verdict:** not a design of its own. The targeted form (section 5.3, part 4) is what ships. S5
  shows 559 of 563 `svc` sites in Bluefin's glibc carry their number in an immediate, so a general
  rewrite of libc is mechanical if it is ever needed.

### 5.6 User namespaces and real bubblewrap

- **Against:** not available to apps (section 4).
- **Verdict:** no for unrooted devices. Selkie's root mode (`droidc enter`) already uses real
  namespaces where the user has `su`; keep it.

### 5.7 A virtual machine (AVF)

- **For:** a real kernel: systemd as PID 1, cgroups, namespaces, podman. It would close class B and
  most of class C.
- **Against:** AVF's APIs need `MANAGE_VIRTUAL_MACHINE`, held by preinstalled apps only;
  custom images need a permission "not for use by third-party applications". The Linux Terminal runs
  on Pixels and one Exynos Samsung; GPU acceleration is Pixel 10 only (**cited**).
  `related-projects-and-gpu.md` reached the same conclusion.
- **Verdict:** not available. Watch each Android release.

### 5.8 User-mode kernels and emulators

- gVisor's rootless mode re-executes in a user namespace (**cited**).
- User-Mode Linux has no arm64 port in mainline (**verified** by the research pass: no
  `arch/arm64/um`).
- Syscall User Dispatch is not enabled for arm64 in mainline (**verified** by the research pass,
  `arch/arm64/Kconfig`), and GKI is older.
- QEMU without KVM runs in an app but is an order of magnitude slower, with no GPU path (**inferred**).
- **Verdict:** none is usable.

### Comparison

| | Works unrooted today | Cost per intercepted call | Static and Go programs | Removes class A | New code |
| --- | --- | --- | --- | --- | --- |
| proot (now) | yes | 6–60 µs | yes | no | none |
| proot + fast path | yes | under 1 µs on the fast path, else as above | yes | no | small |
| Direct run | yes (Cortex, DroidDeck; S9, S10) | about 1 µs trapped, about 0 hooked | by patching, else fallback | yes | large |
| Seccomp notification | yes (an app may create a listener, S9) | as ptrace | yes | partly | large |
| Namespaces | no | 0 | yes | yes | — |
| AVF | no | 0 | yes | yes | — |
| gVisor, UML, SUD | no | — | — | — | — |

## 6. Spikes run for this note

Three places:

- **Host.** An x86_64 Linux 6.18 VM, against Fedora 45 (glibc 2.44, x86_64) and Bluefin LTS arm64
  (`ghcr.io/projectbluefin/bluefin-lts@sha256:baee8880…`, glibc 2.39). The filter is simulated by
  `spikes/seccomp-sim`.
- **Android.** Inside a real app process on the Android emulator: Android 14 (kernel 6.1) and
  Android 16 (kernel 6.6). x86_64 images, software emulation. The Android 17 image (kernel 6.12,
  16 KB pages) never finished booting under software emulation, so no app could be installed there:
  its filter was read from the image, and the launcher ran from the adb shell.
- **arm64.** A Linux 6.8 arm64 kernel in QEMU, running Bluefin's own arm64 loader, libc, bash,
  coreutils and Python under the allowlist bionic builds for arm64 apps on Android 14 and 16.

Outputs are in `spikes/results/`.

| # | Question | Where | Result |
| --- | --- | --- | --- |
| S1 | Is seccomp notification cheaper than ptrace? What does an in-process trap cost? | Host | No. In-process trap is about 17 times cheaper than either |
| S2 | Which trapped calls does guest glibc make at start, and does a tunable avoid them? | Host | `rseq` and `set_robust_list`; each is fatal alone. `glibc.pthread.rseq=0` avoids `rseq`. Nothing avoids `set_robust_list` |
| S3 | Does a handler installed before the guest starts remove the need to patch? | Host | Partly. Start-up works; threads and, on newer glibc, `fork` do not |
| S4 | Must patching change the image? | Host | No. Side copies ahead in the library path work |
| S5 | Is the arm64 patch mechanical on Bluefin's glibc? | Host | Yes. Every site matches the encodings DroidDeck's patcher looks for |
| S6 | How much of a real image does a preload hook miss? | Host | 8 static and 20 dynamically linked Go executables of 1,821 |
| S7 | What does starting a program through the launcher cost? | Host | 1.65 ms, against 1.04 ms direct and 4.63 ms under proot |
| S8 | Is answering `ENOSYS` enough for every trapped call? | Host | No. `tar` fails on `openat2` until the handler emulates it |
| S9 | Does the design hold under the real app filter and SELinux? | Android 14, 16 | Yes |
| S10 | Does it hold on arm64, with the arm64 patch and the arm64 filter? | arm64 | Yes. Identical results under the Android 14 and 16 lists |
| S11 | What exactly does the filter trap, per version? | Host, checked on Android | A list per version for 14 to 17. The trapped set shrinks: 103, 101, 98 calls on arm64 for 14, 15, 16, and three more allowed on 17 |
| S12 | Which trapped calls can a Bluefin guest make at all? | Host | 66 kinds, in five files of 4,702; everything else goes through libc |
| S13 | Can a guest with its own seccomp sandbox run? | Host, arm64, Android 16 | Yes, once the hook chains SIGSYS handlers and keeps SIGSYS unblocked |
| S14 | Do 16 KB pages change anything? | Host, Android 17 kernel | The launcher must be linked 16 KB-aligned. arm64 guests are 64 KB-aligned already; x86_64 guests cannot load |

### S1. Cost per intercepted call

`spikes/icept-bench`, 200,000 iterations, nanoseconds per iteration.

| Mechanism | `getppid()` | `openat` + `close`, interceptor reads the path |
| --- | --- | --- |
| None | 94 | 618 |
| SIGSYS handler in the process | 1,336 | 1,885 |
| Seccomp notification, supervisor continues the call | 22,278 | 24,177 |
| Seccomp notification, supervisor injects the descriptor | — | 24,195 |
| ptrace, one stop (proot's best case) | 23,789 | 25,429 |
| ptrace, entry and exit stops | 45,747 | 48,518 |

DroidDeck's arm64 figures agree: 0.83 µs in-process, 5.7–43 µs for notification, 6.2–61 µs for ptrace
(**cited**). Anything answered by another process pays for a context switch each way.

### S2 and S3. glibc under the filter

`spikes/nolaunch` installs a SIGSYS handler, maps the guest's `ld.so` and jumps to it.

| Case, under the filter | Exit |
| --- | --- |
| Guest `ld.so` started by `execve` | 159 (SIGSYS) |
| Same with `GLIBC_TUNABLES=glibc.pthread.rseq=0`, only `rseq` trapped | 0 |
| Same, `rseq` and `set_robust_list` trapped | 159 |
| Launcher: `true`, bash builtins, `test -r` (`faccessat2`) | 0 |
| Launcher: `sort --parallel=4` on a small input (no thread is started) | 0 |
| Launcher: bash subshell (`fork`) | 159 |
| Launcher: `tar -cf` (`openat2` answered `ENOSYS`) | 2 |

`strace` shows the forked child calling `set_robust_list` while glibc still has signals blocked, so
the kernel kills it without running the handler. That is why Cortex and DroidDeck patch the call
sites. S10 adds two details: Bluefin's glibc 2.39 does not block signals in a single-threaded
`fork`, so that case survives unpatched there, and thread creation never does.

### S4 and S7. Side cache and exec routing

`spikes/elfpatch` writes patched copies of `ld.so` and `libc.so.6` to a cache directory (four sites
in libc). `spikes/execshim` is a preload that sends `execve` back through the launcher. With the
cache first in the library path, under the filter:

| Case | Exit |
| --- | --- |
| bash subshell and pipe (`fork`) | 0 |
| Pipeline of three programs, no exec shim | 159 |
| Pipeline of three programs, with exec shim | 0 |
| Threads inside an exec'd child | 0 |
| 200 program launches | 0 |

The image's `libc.so.6` is unchanged afterwards. 500 launches of `true`: 524 ms through the guest
loader with no filter, 827 ms through the launcher and shim under the filter, 2,316 ms under proot.

The proot here is Ubuntu's 5.1.0, built without seccomp acceleration (`seccomp_filter = no`), so it
stops on every call and is slower than Selkie's. `find /usr` over 4,658 files took 24 ms direct and
1,755 ms under it. Use DroidDeck's device ratios in section 5.3 for planning, not these.

### S5. Call sites on Bluefin LTS arm64

`spikes/tools/svc-sites.py`, by disassembly.

| File | `svc` sites | Number in an immediate `mov x8` within 16 instructions | `set_robust_list` | `rseq` | `clone3` |
| --- | --- | --- | --- | --- | --- |
| `ld-linux-aarch64.so.1` | 51 | 51 | 1 | 1 | 0 |
| `libc.so.6` | 512 | 508 | 2 | 1 | 1 |

All six sites use the exact `mov x8, #nr` encodings DroidDeck's patcher searches for, at most 6
instructions before the `svc`.

### S6. What a hook would miss on Bluefin LTS arm64

`spikes/tools/elf-census.py` over `/usr` and `/opt`.

| Kind | Count | Which |
| --- | --- | --- |
| Dynamic executables | 1,813 | all but one use `/lib/ld-linux-aarch64.so.1` |
| Static, Go | 6 | `tailscale`, `tailscaled`, `uupd`, `uwelcome`, `umotd`, `chairlift-helper` |
| Static, glibc | 2 | `ldconfig`, `catatonit` |
| Dynamic, Go | 20 | `podman`, `buildah`, `skopeo`, `toolbox`, `containerd`, `fzf`, `gum`, `rhc`, … |
| setuid or setgid | 24 | `sudo`, `su`, `pkexec`, `mount`, `passwd`, … |

Of the Go programs, `skopeo`, `fzf`, `gum`, `tailscale` and Bluefin's own `uupd` and `uwelcome` are
ones a user runs; the container tools already cannot work (class C). Homebrew and Flatpak add
programs this census does not see.

### S9. Inside a real Android app

`spikes/android-harness` is a minimal app (`targetSdk` 34) that runs a shell script as its own child.
The process is `u:r:untrusted_app`, `Seccomp: 2`, one filter, no capabilities. The launcher and probe
are built against bionic and shipped as `lib*.so`; the Fedora rootfs and the side cache are unpacked
in the app's data directory.

What the process may do (`spikes/probe`), the same on Android 14 and 16 unless noted:

| Check | Result |
| --- | --- |
| `rseq`, `set_robust_list`, `openat2`, `faccessat2`, `fchmodat2`, `io_uring_setup`, `futex_waitv`, `setuid`, `chroot`, `mount`, `shmget`, `semget`, `open_tree` | SIGSYS |
| `clone3`, `epoll_pwait2` | SIGSYS on 14; reach the kernel on 16 |
| `close_range`, `statx`, `memfd_create`, `pidfd_open` | allowed |
| `ptrace(PTRACE_TRACEME)`, installing a seccomp filter, creating a seccomp listener, `process_vm_readv` | allowed |
| `unshare(CLONE_NEWUSER)` | `EINVAL` |
| `unshare(CLONE_NEWNS)`, `unshare(CLONE_NEWPID)` | `EPERM` |
| `execve` of a file in app storage | `EACCES` |
| `execve` of the same file through `/system/bin/linker64` | runs |
| `mmap` of that file with `PROT_EXEC`; `mprotect` to writable and back to executable | allowed |
| Anonymous writable and executable memory; executable `memfd` mapping | allowed |
| `link(2)` in app storage | `EACCES` |
| `symlink(2)` in app storage | allowed |
| Netlink route socket | `socket` allowed, `bind` `EACCES` |

The launcher against the Fedora 45 guest (`android-harness/suite.sh`):

| Case | Android 14 | Android 16 |
| --- | --- | --- |
| Stock libc: `true`, bash builtin | 0 | 0 |
| Stock libc: bash subshell (`fork`) | 159 | 159 |
| Stock libc: threads | not run | 159 |
| Side libc: bash subshell | 0 | 0 |
| Side libc: `exec` of a guest program, no hook | 126, `Permission denied` | 126, `Permission denied` |
| Hook: `exec`, three-program pipeline, `find -exec`, `PATH` search | 0 | 0 |
| Hook: threads in an exec'd child (`sort --parallel=4`, 300,000 lines) | small input only | 0 |
| Hook: `tar` round trip | 0 | 0 |
| Hook: guest with its own seccomp sandbox (S13) | not run | 0 |
| 100 launches of guest `true`, against 100 of Android's own `true` | 95 s, 106 s | 125 s, 120 s |

Under software emulation the cost of creating a process swamps everything else, so the last row only
shows that the launcher adds nothing visible there. S7 and S10 have the ratios.

Three things only showed up here:

- **`LD_PRELOAD` breaks Android's own programs.** Android's linker reads the variable too and fails
  to load a glibc library, in the launcher and in every Android tool the guest starts. The hook has
  to go in by the loader's `--preload` argument, never by the environment.
- **x86_64 is a harder target than arm64.** The filter traps the old calls glibc on x86_64 still
  makes. The spike handler translates 33 of them, but a program that resets signal handlers by raw
  `rt_sigaction` after `fork` dies on the next one (Chromium does, on `dup2`; seen on the host under
  the x86_64 list). arm64 has none of these calls. Keep the x86_64 emulator on proot.
- **The image's read-only directories.** `tar` cannot fill a mode-555 directory without root. droidc's
  unpacker already has to handle this for proot; nothing new, but the side cache must too.

### S10. arm64 kernel under bionic's arm64 filter

`spikes/arm64-vm/init`. Each case ran under the Android 16 list and the Android 14 list; the results
are identical.

| Case | Exit |
| --- | --- |
| Guest `true` by plain `execve`, no launcher | 159 |
| Launcher, stock libc: `true`, bash builtin, bash subshell (`fork`) | 0 |
| Launcher, stock libc: `sort --parallel=4` on 400,000 lines; Python threads | 159 |
| Side libc: bash subshell; `sort --parallel=4` on 400,000 lines (output checked) | 0 |
| Side libc: `exec` of a guest program, no hook | child 159 |
| Hook: `exec`, three-program pipeline, threads in an exec'd child, `find -exec`, `PATH` search, file tools, `tar` round trip | 0 |
| Hook: Python, 8 threads and `subprocess` (`execv`) | 0 |
| Hook: missing program | 127, `No such file or directory` |
| Side `ld.so` as well: number of trapped calls across that whole set | 0 |
| Static glibc program (`ldconfig`) through the launcher | 159 |
| A program blocks every signal, then calls libc's `accept()`: launcher only | 159 |
| Same with the hook | 0; the handler turned `accept` into `accept4` |

With only libc patched, each program start traps `set_robust_list` and `rseq` once in `ld.so`, with
signals unblocked, and the handler answers. With `ld.so` patched too, nothing is trapped at all.

200 launches of `true`: 17.3–18.9 s directly, 28.5–29.7 s through the launcher and hook under the
filter, a ratio of 1.6 (S7 measured 1.6 on x86_64). `find` over 741 files: 0.63–0.67 s against
0.80–0.86 s. The values are from emulation; the ratios are what carry over.

### S11. The filter, per version

`spikes/tools/bionic-allowlist.py` applies the rule in bionic's `genseccomp.py` to bionic's own
files. Section 4 has the result. Two checks:

- Every call the probe tried on Android 14 and 16 behaved as the generated list says, including the
  version difference for `clone3` and `epoll_pwait2`.
- `spikes/seccomp-sim --allowlist` enforces a generated list as Android does: allow what is listed,
  trap the rest. S10 and S13 ran under it.

Android 17 has no bionic tag on the mirror yet, so `spikes/tools/seccomp-policy-so.py` reads the
compiled filter out of `libseccomp_policy.so` from the Android 17 emulator image and runs it for
every call number. Against the generated Android 16 list for x86_64 it differs in four of 228
entries, which also checks the generator against a shipped filter:

| Call | Android 16 | Android 17 image |
| --- | --- | --- |
| `openat2`, `faccessat2`, `fchmodat2` | trapped | allowed |
| `getdents` (x86_64 only) | allowed | trapped |

`rseq`, `set_robust_list`, `futex_waitv`, `io_uring_*` and `accept` are still trapped, so the patch
and the handler are still needed on Android 17, with less to emulate.

The first version of `seccomp-sim` trapped a hand-picked list and was wrong in one place:
`setresuid` is allowed. Android keeps it because the zygote installs the filter before it changes
uid.

### S12. Which trapped calls a Bluefin guest can make

`spikes/elfpatch --census` reads every arm64 ELF under `/usr` and `/opt`, finds each `svc`, and
looks for the call number loaded before it. Against the Android 16 list:

| | Count |
| --- | --- |
| arm64 ELF files | 4,702 |
| `svc` sites | 2,676 |
| Sites with a trapped number | 233, of 66 kinds |
| Files that contain any | 5: `libc.so.6`, `ld-linux-aarch64.so.1`, `liburing` (two builds), and the static `ldconfig` and `catatonit` |
| Sites whose number is not an immediate | 384, in 92 files |

So the handler's list is closed by libc's wrappers. `spikes/results/bluefin-arm64-trapped-sites.txt`
names all 66; the ones a desktop session can reach are `rseq`, `set_robust_list`, `faccessat2`,
`fchmodat2`, `accept`, System V IPC, POSIX message queues, the `set*id` family and `io_uring_*`.

The 384 other sites are the generic `syscall()` function and the Go and Rust runtimes (`podman`,
`tailscale`, `gum`, `sq`), which take the number from a register. `openat2` has no wrapper in glibc
2.39 and arrives that way. The handler sees those at run time; a census cannot.

### S13. Guests with their own seccomp sandbox

Selkie#355 is Firefox's content sandbox failing under proot. Under direct run there is no tracer, but
a different conflict: a process has one SIGSYS handler, and both the launcher and the sandbox want
it. `spikes/sandboxsim` installs its own filter (trap action) and its own SIGSYS handler, as a content
process does, then makes a call each filter traps, starts a thread and starts a child.

| Case | Result |
| --- | --- |
| Hook without handler chaining | The sandbox's handler receives `faccessat2`, a call it does not know. A real content process aborts there |
| Hook with chaining | Android's traps go to the launcher's handler, the sandbox's traps to its own. Thread and child work |

The same result on the host, on arm64 under both lists, and inside the app on Android 16. The hook
(`spikes/execshim`) wraps `sigaction`: it keeps the slot, and sends each trap to the launcher's
handler if Android's list traps that call and to the guest's handler otherwise.

A second conflict appeared with GNU `sort`, which blocks SIGSYS with its other clean-up signals while
it removes a temporary file. Any trapped call inside that window is fatal. The hook now takes SIGSYS
out of every mask a program sets; with that, the 300,000-line pipeline passes on the host and on
Android 16.

Real Chromium (headless shell, build 1243), a page with script and a worker, under the Android 16
list in its arm64 shape, through the launcher and hook:

| Case | Result |
| --- | --- |
| `--no-sandbox`: browser, zygote, GPU, network and renderer processes | Page rendered. Traps: `set_robust_list` 4, `pkey_alloc` 2 |
| Before the hook answered `/proc/self/exe` on `exec` | Every child failed to start: the kernel names the launcher there |
| Chromium's sandbox on, no namespaces, no launcher | `No usable sandbox!` |

The last row is class C, not a launcher matter: Chromium will not start its sandbox without user
namespaces or a setuid helper, under proot or anything else. Firefox itself was not run; no build is
installed here. Its content sandbox has the shape `sandboxsim` reproduces.

### S14. 16 KB pages

Every loadable segment has to be aligned to the page size. Bluefin LTS arm64: 4,700 of 4,703 ELF
files are aligned to 64 KB. The other three are two kernel vDSO images and `/usr/bin/uupd`, which is
an x86_64 binary in the arm64 image and cannot run on arm64 at all. Fedora 45 x86_64 is aligned to
4 KB throughout, as every x86_64 distribution is.

On the Android 17 image's kernel (6.12, 16 KB pages), from the adb shell:

| Case | Result |
| --- | --- |
| Launcher linked with the NDK's default alignment | Android's linker refuses to load it |
| Launcher linked with `-z max-page-size=16384` | Starts, and maps the guest `ld.so` |
| Fedora x86_64 guest through it | Guest `ld.so` refuses `libc.so.6`: `ELF load command address/offset not page-aligned` |

So the launcher and every `lib*.so` Selkie ships must be linked 16 KB-aligned, which Google Play
already requires. A 4 KB-aligned guest cannot run on a 16 KB kernel under any launcher, proot
included, since the guest's own loader does the mapping. That rules out x86_64 guests there and
nothing else: the arm64 images droidc targets are 64 KB-aligned, the alignment under which the same
binaries run on 16 KB and 64 KB arm64 kernels elsewhere (**inferred**; no arm64 16 KB kernel was
available to run it).

### What the spikes changed in the design

1. The hook is loaded by the loader's `--preload` argument, not `LD_PRELOAD` (S9).
2. The hook owns the SIGSYS handler slot and chains to the guest's handler (S13).
3. The hook keeps SIGSYS out of every signal mask a program sets (S13, S10).
4. `exec` coverage is the whole family, `execv`, `execvp`, `execvpe`, `posix_spawn` and
   `posix_spawnp`: glibc reaches `execve` internally where a preload cannot see it. Python and Rust
   children died until each was wrapped (S10, S13).
5. `/proc/self/exe` is answered on `readlink` and on `exec` (S13).
6. The handler emulates `accept` on arm64, which no earlier list of trapped calls mentioned (S11).
7. Always patch libc, whatever the glibc version: unpatched `fork` works on 2.39 and not on 2.44, and
   threads work on neither (S3, S10). Patch `ld.so` too and a program start traps nothing.
8. A patch must set the whole result register. The first x86_64 patch wrote a 32-bit value; one
   glibc build then read a failed `clone3` as success and `pthread_create` returned with no thread
   (found in S13, fixed in `spikes/elfpatch`). The patcher needs a thread-creation test per image.

## 7. Unknowns, and how each was closed

The first version of this note left six questions for a device. Five are now answered by a spike;
the sixth is bounded by the design.

| # | Question | Answer | Closed by |
| --- | --- | --- | --- |
| D1 | Does the launcher design hold under the real filter and SELinux? | Yes. Inside a real app on Android 14 and 16 (x86_64), and on an arm64 kernel under bionic's arm64 lists for 14 and 16, with the same exit codes as S3 and S4 | S9, S10 |
| D2 | Which calls does a guest actually trap? | A closed list of 66 kinds, reachable only through libc, `ld.so` and `liburing`. A start of bash, coreutils, `tar`, `sort` and Python traps nothing once both are patched | S11, S12, S10 |
| D3 | What is gained? | Per intercepted call, 17 times less than ptrace or notification. Per program start, 1.6 times a direct start on x86_64 and on arm64, against 4.4 times for an unaccelerated proot (S7) | S1, S7, S10 |
| D4 | Do the browser sandboxes work? | A seccomp sandbox of the Firefox kind works once the hook chains handlers. Chromium renders with `--no-sandbox`; its own sandbox cannot start without namespaces under any launcher | S13 |
| D5 | Does it survive other Android versions, page sizes and vendors? | Versions 14 and 16: run. 15: same filter as 16 for every call the guest met. 17: filter read from the image; it traps less. 16 KB pages: link the launcher 16 KB-aligned; arm64 guests are already aligned. Vendors: not testable here; see below | S9, S11, S14 |
| D6 | Can Cortex's runtime start a Fedora-family guest? | No longer needed to decide anything. The spike launcher and hook, under 700 lines of Rust with the patcher, start Fedora 45 and Bluefin LTS guests. Cortex stays a reference (its Go layer, `gosys`, especially); its AAR has no x86_64 build and was not run | S9, S10 |

### What only a device can add

None of these can change the recommendation, because proot stays the selectable launcher and the
automatic fallback. They are acceptance tests for phase 1, to run on the SM-X730 first.

| Test | Why it is not an unknown | If it fails |
| --- | --- | --- |
| `android-harness` suite, built for arm64, against the Bluefin deployment | S9 covers the app sandbox and S10 covers arm64; this is the two together | Fix, or that device stays on proot |
| The same suite in an app on Android 17 and on a 16 KB-page arm64 device | The filter is known and traps less than 16 (S11); the alignment rule is known (S14). The emulator image would not boot here | Fix, or those devices stay on proot |
| Vendor kernels and policies (DroidDeck#4318: guests killed within 77 ms on a OnePlus 13) | The filter comes from bionic, which S11 reproduces; vendor additions are outside it | The launcher runs `true` through itself when a container starts and falls back to proot if that fails |
| Absolute timings: program start, an `rpm` transaction, keeper CPU (droidc#348) | The ratios are measured (D3). DroidDeck's device figures agree (**cited**) | Nothing to decide; record them |
| Flathub Firefox with its content sandbox on (Selkie#355's test) | The mechanism is proven with a stand-in (S13) | Selkie keeps today's `MOZ_DISABLE_CONTENT_SANDBOX` workaround for that app |
| GNOME session start under both launchers | Needs phase 2 parity first; it is an outcome, not an input | Direct run does not become the default (phase 3) |

## 8. Plan

### Phase 0: spikes

Done, in section 6. The spike code is throwaway but its tests are not: `seccomp-sim --allowlist`,
`sandboxsim`, the arm64 VM suite and the Android harness go into droidc's CI as they are.

### Phase 1: a flag-gated launcher

- `shell-spec` already has `launcher.kind` (`proot`, `chroot`). Add `direct`.
- New Rust crates in droidc, following the stated preference for Rust in native components:
  - `launcher`: freestanding, built for bionic, shipped as `lib*.so`. Holds the SIGSYS handler.
  - `guesthook`: the preload. Starts from the shims' rules (no allocation, per-thread re-entrancy
    guards) and from the eight points at the end of section 6.
  - `elfpatch`: the call-site patcher, writing to a cache keyed by file digest under the container's
    state directory. `droidc-verify` keeps checking the untouched deployment. It patches `ld.so` and
    `libc`, and refuses an image whose sites it cannot find or whose thread-creation test fails.
- Cortex's hook is C and Apache-2.0: the reference for path mapping and for Go binaries. DroidDeck's
  `tools/nativeguest/` is GPL-3.0 and is read, not copied.
- The handler's list comes from `tools/bionic-allowlist.py`, regenerated for each Android release
  and checked against the shipped filter with `tools/seccomp-policy-so.py`.
- The launcher and hook are linked 16 KB-aligned (S14).
- A self-test at container start: run `true` through the launcher; on failure use proot and say so.
- Scope: an interactive shell and `rpm`, `dnf`, `flatpak` command lines in one container.
- Exit: the acceptance tests in section 7 on the SM-X730.

### Phase 2: parity with section 2

Move each job into the hook, in order of what a GNOME session needs: path and identity views,
`openat2` emulation with its `RESOLVE_*` flags, Unix socket paths, link counts, `/proc` views
including cgroup and root, then System V IPC, evdev and netlink. `ifshim` and `usbshim` already cover
part of the last two for dynamic programs.

### Phase 3: default and fallback

- Direct run becomes the default per container once a GNOME session starts and Firefox's sandbox
  test passes on two vendors.
- Fallback to proot is chosen by the launcher from the ELF: no `PT_INTERP`, a Go build ID, a non-glibc
  or pre-2.36 interpreter, 32-bit, or an x86_64 host. The spawn server already starts a second proot
  for sudo and bwrap; the same path serves these.
- Unlike DroidDeck, keep the setting. Their tracker has two requests to bring it back.

## 9. Risks

| Risk | Mitigation |
| --- | --- |
| Vendor kernels or filters kill direct-run guests | Self-test at container start with automatic fallback; proot stays selectable |
| A bootc image updates glibc and the patcher no longer matches | Patch by digest at deploy time; refuse direct run and fall back when a site is not found or the thread test fails |
| A new Android release traps more calls | Regenerate the list from bionic, or read it from the image, at each release. S11: from 14 to 17 the trapped set only shrank, apart from one x86_64-only call |
| Hook bugs are harder to see than proot bugs | A fail log in the hook, equal to `PROOT_FAIL_LOG`, from the first version. The spike launcher's `NL_TRAPLOG` is the model |
| A guest blocks SIGSYS by a raw system call, or resets handlers by one | The hook cannot see it. Rare on arm64, where few calls are trapped; fatal on x86_64 (S9). Fallback |
| Two launchers double the test matrix | CI runs the guest end-to-end tests under both; the stand-in checks skill gains a launcher axis |
| Robust mutexes stop working when `set_robust_list` is answered without the kernel | Same as under proot today. Check PipeWire and dbus on device |
| Raw-syscall callers see host paths | The SIGSYS handler cannot help: these calls are allowed. Go and static patching, or fallback |

## Appendix A. Issues covered

Open unless marked closed (c). Classes as in section 3.

**droidc** — A: #348, #381, #173c. B: #342, #114, #303, #344, #294, #175c, #139c, #50c, #157, #129,
#196c, #191c. C: #10c, #11c, #107, #291, #13c, #140, #329, #147c, #150, #343, #341, #190c, #73, #115,
#123, #112, #12c, #47c, #333, #334, #78, #64. D: #237c, #221c, #116, #46c. Shim mechanics: #86c,
#335, #347c, #268c, #177c. Replacement: #124.

**Selkie** — A: #355, #346, #340, #357, #312c, #226, #345. B: #353, #351, #352c, #69c, #15c, #10,
#176c. Call coverage in proot: #323, #198, #195c, #359c, #398. C: #14c, #356c, #173c, #168c, #72c,
#9c, #236c, #71c, #70c, #16c, #68c, #157, #233c, #254c, #232, #229c, #230c, #329, #328, #172c.
D: #293c.

**rookery** — A (cost and call coverage): #1, #19. B: #30, #13. Identity: #10, #18, #70.

Coverage note: the tracker search available here was semantic, not literal. Candidates came from
every title plus cross-references, so an issue that mentions proot only in its body could be missing.

## Appendix B. Sources

- droidc: `docs/droiddeck-runtime-internals.md`, `docs/systemd-on-proot.md`, `docs/design-mvp.md`,
  `docs/related-projects-and-gpu.md`. Selkie: `third_party/proot/README.md`,
  `shared/engine/.../proot/ProotCommandBuilder.kt`, `docs/architecture.md`.
- Trackers of droidc-dev/droidc, Selkie and rookery, read 2026-12-27.
- [Droid-Deck/DroidDeck](https://github.com/Droid-Deck/DroidDeck) at `575defc`:
  `tools/nativeguest/`, `ElfSeccompPatch.kt`, `BwrapSpawner.kt`,
  `docs/development/proot-performance.md`, `tools/proot/PATCHES.md`; issues #3838, #4318, #4062,
  #4231.
- [ssfuisu/cortex](https://github.com/ssfuisu/cortex) at `50ccea5`: `docs/TECHNICAL.md`,
  `docs/embedding.md`.
- [termux/proot](https://github.com/termux/proot) at `60df4f2`;
  [localdesktop/proot-rs](https://github.com/localdesktop/proot-rs).
- bionic `libc/SECCOMP_*.TXT`, `SYSCALLS.TXT` and `tools/genseccomp.py` at
  [aosp-mirror/platform_bionic](https://github.com/aosp-mirror/platform_bionic) `731631f` and at
  tags `android-14.0.0_r1`, `android-15.0.0_r1`, `android-16.0.0_r1`.
- Android emulator system images `android-34;aosp_atd`, `android-36;aosp_atd` and
  `android-37.0;google_apis_ps16k` (build `CE2A.260420.051.A3`), x86_64. Ubuntu's arm64 kernel 6.8.0-155 from
  cloud-images.ubuntu.com.
- `gki_defconfig` in aosp-mirror/kernel_common; `arch/arm64/Kconfig` and `arch/um/Kconfig` in
  torvalds/linux.
- Android 17 behaviour changes:
  <https://developer.android.com/about/versions/17/behavior-changes-all>,
  <https://developer.android.com/about/versions/17/behavior-changes-17>.
- [zpoline](https://www.usenix.org/system/files/atc23-yasukata.pdf),
  [ASC-Hook](https://arxiv.org/abs/2412.05784).
