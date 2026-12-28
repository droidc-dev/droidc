# The direct launcher

`droidc-launch` runs a guest's programs on unrooted Android without proot: no tracer, no second
process per call. It is a second launcher kind next to proot, chosen per container, off by default.
The case for it, the alternatives and the spikes are in
[`../proot-alternatives.md`](../proot-alternatives.md); this page is what was built.

| Piece | Where | What it is |
|---|---|---|
| Launcher | `crates/droidc-launch` | A freestanding static program. Maps the guest program and its loader, answers path and identity system calls in-process. Shipped as `libdroidc-launch.so`. |
| Patcher | `crates/elfpatch` | Rewrites the three system calls glibc makes at every program and thread start that Android traps. A library droidc links. |
| Side cache | `crates/droidc/src/direct.rs` | Patched copies of the guest's loader and libc, in the container's state, bound over the originals. |
| Hook | `crates/guesthook` | An `LD_PRELOAD` library that takes libc's commonest file calls to the launcher without a trap. Shipped as `libguesthook.so`. |
| Spec | `shell-spec --launcher direct` | The same tree, binds, environment and shims as proot, plus the side-cache binds. |

## Why it can work at all

Android lets an app map its own files executable but not `execve` them, except from the APK's
native library directory. Its seccomp filter traps a list of system calls with SIGSYS rather than
killing. So one program in `nativeLibraryDir` can load any guest program with `mmap`, and a SIGSYS
handler can answer the calls the guest needed a different answer for.

## How a program runs

1. Selkie starts `libdroidc-launch.so` with proot's own options (below) and the program.
2. The launcher finds the program in the guest (`PATH`, `#!` lines, symlinks), maps it and its
   `PT_INTERP` loader with `mmap`, as the kernel would.
3. It installs a SIGSYS handler and its own seccomp filter. The filter traps every system call that
   takes a path, the identity calls, `rt_sigaction` and `clone3`, unless the call comes from the
   launcher's own code. The launcher is linked at a fixed address (`0x1000000000`) so the filter can
   tell by the instruction pointer, in every process of the tree.
4. It rewrites the auxiliary vector, the process name and `/proc/self/cmdline` to the guest
   program's, and jumps to the loader.
5. Each trapped call arrives in the handler, which calls `calls::dispatch`: the guest path is
   walked component by component into a host path (binds by longest prefix, absolute symlinks are
   guest paths, `..` stops at the guest's root), the real call is made from the launcher's code, and
   the result goes back in the signal frame.
6. A guest `execve` re-executes the launcher with the saved options and the new program. This is
   the only `execve` the tree ever makes, and it is of a file Android allows. The options travel as
   one packed argument (`--opts`, internal), so the handler has no list to copy.

The handler runs on the guest's alternate signal stack when it has one (it must: a Go goroutine's
own stack is smaller still). Rust programs set one of 8 KB, and the kernel's signal frame takes up
to half of that on a machine with AVX-512. So the handler keeps its stack use under about 1.5 KB:
path buffers come from a fixed pool, and `execve` maps memory for an argument list of more than 24.

Because the filter is the mechanism, every program is covered whatever made the call: glibc, musl,
a static binary, Go's own system call stubs. The hook and the patched libc are optimisations on top
and nothing depends on them.

### What the dispatcher answers

- **Paths**: `openat`, `openat2`, `newfstatat`, `statx`, `faccessat`/`faccessat2`, `readlinkat`,
  `getcwd`, `chdir`, `mkdirat`, `mknodat`, `unlinkat`, `renameat`/`renameat2`, `linkat`,
  `symlinkat`, `fchmodat`/`fchmodat2`, `fchownat`, `utimensat`, `truncate`, `statfs`, the xattr
  calls, `inotify_add_watch`, `chroot` (to `/` only), `execve`/`execveat`, and the unix-socket
  addresses of `bind`, `connect` and `sendto`.
- **x86-64's old calls** (`open`, `stat`, `access`, `pipe`, `dup2`, `fork`, ...), which Android
  traps and old or static programs still make, translated to their modern forms.
- **link2symlink**: a name that leads into one of proot's `.l2s.` chains is a regular file with the
  chain's link count, so deployments made for proot read the same. Both `.l2s.` (Termux) and
  `.proot.l2s.` (upstream) are recognised.
- **Hard links** (`link`, `linkat`), under `--link2symlink`: Android refuses `link(2)` to an app,
  and rpm, Flatpak and git need it. The launcher makes each one a chain in proot's form (`l2s.rs`
  has the layout), keeps the count in the data file's name as names are added, removed (`unlink`)
  and replaced (`rename`), and removes the file with its last name. A container's links are
  therefore the same under either launcher. A hard link to a symlink becomes a second symlink with
  the same target.
- **`O_TMPFILE`**, under `--link2symlink`: refused with `EOPNOTSUPP` unless `O_EXCL` says the file is
  never to be named. Naming it takes a link Android does not allow, and every caller has a fallback
  for filesystems without the feature (ostree and Flatpak write a named temporary file).
- **Permission bits, for root** (`lift.rs`): root ignores them, and the app that plays root under `-0`
  is only the files' owner. A call refused with `EACCES` runs once more with the owner's bits added
  to the file and its directory, which are then put back, as under proot. rpm needs this: a bootc
  image's directories under `/usr` are 0555. A guest that is not root (`-i`) is refused.
- **Identity**: `-0` and `-i UID:GID` as under proot. File owners are shown as the guest's id;
  `chown`, `setuid`, `setgroups` and their kin report success to a guest that is root.
- **`/proc/self/exe`** is the guest program. Other procfs links are the kernel's, with host paths
  mapped back to guest paths.
- **Signals**: the guest's own SIGSYS action is kept by the launcher and run for traps that are not
  the launcher's; SIGSYS is taken out of every mask the guest sets, because a trapped call made
  with SIGSYS blocked kills the process.
- **Android's own traps**: `rseq`, `set_robust_list`, `clone3` and `epoll_pwait2` answer `ENOSYS`,
  which glibc handles. So do the newer calls that take a path (`open_tree` and its kin, `getxattrat`):
  let through, they would name the host's files. `clone3` is always refused: `posix_spawn` uses it with
  `CLONE_CLEAR_SIGHAND`, which would drop the handler in the child. `accept` becomes `accept4`.

## Command line

A subset of proot's, so Selkie builds one argument list for both:

```
droidc-launch [-r ROOTFS] [-b HOST[:GUEST][!]]... [-w CWD] [-0 | -i UID:GID] [--link2symlink]
              [--l2s-dir HOSTDIR] [--l2s-prefix .l2s.|.proot.l2s.]
              [--hook GUESTPATH] [--trace] [--argv0 NAME] [--] PROGRAM [ARGS...]
```

The root and the host side of each bind are taken by their real paths, symlinks followed (Android's app directory is reached through `/data/user/0`, droidc's tree through
`current`): the kernel names a working directory by its real path, and a relative path must find
its way back into the guest from it. Of the root and the binds that hold a host path, the innermost
names it: droidc binds the container's state directory, which holds the root itself. A bind over `/`
replaces the root (droidc's bubblewrap stand-in starts `--bind / /` this way).

`--l2s-dir` is proot's `PROOT_L2S_DIR`: the host directory, on the tree's filesystem, where the
files behind new hard links go; without it they sit next to the file. It is written into the
links as given: proot resolves a chain as guest paths, so Selkie binds the directory at its own
path, and both launchers then read the same chain. `--l2s-prefix` picks which of
proot's two names new chains get (Termux's `.l2s.` unless said).

`--kill-on-exit` and `--sysvipc` are accepted and do nothing. `--hook` names the guest path of
`libguesthook.so`; the launcher puts it first in `LD_PRELOAD` for programs whose loader is glibc's,
when the guest's tree has a file there (a sandbox with another root, such as a Flatpak runtime
through droidc's bubblewrap stand-in, keeps the option and has none). `--opts` is the launcher's
own: the options a guest's `execve` passes on, packed into one argument. With Selkie's
binds that argument is several times a path's length; arguments and environment entries are read
whole, whatever their length.
`--trace` prints each answered call to standard error.

## The side cache

glibc calls `set_robust_list` and `rseq` at every program and thread start, and `clone3` at every
thread creation and `posix_spawn`. Each is a trap. `elfpatch` finds the call sites where the number
is loaded immediately before the call instruction, in straight-line code, and replaces the pair
with "return `ENOSYS`". Anything else is left for the handler.

`shell-spec --launcher direct` patches the guest's loader and libc into
`<container>/direct/<deployment>/` and adds a file bind for each over the path the guest ends at.
The copies are named by the source's size and modification time and made once. The deployment is
never written, so it stays identical to its digest; a new deployment or a rollback gets its own
copies and the old ones are removed. `launcher.patched` lists the guest files covered. If a file
cannot be read or has none of the calls (musl), nothing is bound and the launcher works unpatched.

## `shell-spec` data

```json
"launcher":{"kind":"direct","requires_root":false,"link2symlink":true,
            "hook":"/usr/lib/droidc/guesthook.so",
            "patched":["/usr/lib64/ld-linux-aarch64.so.1","/usr/lib64/libc.so.6"],"warnings":[]}
```

`rootfs`, `binds`, `env`, `shims` and the font bridge are as for proot, with the side-cache binds
appended to `binds`. `droidc version` lists the feature `launcher-direct`.

## Where this departs from the proposal

- **Fallback is per container, not per program.** The proposal's "fall back to proot for programs
  the patcher cannot handle" assumed the patcher was needed for correctness. With the launcher's own
  filter it is not: unpatched and static programs run. And a tree under the launcher's filter cannot
  hand one program to proot, because proot needs `execve` of the guest binary. Selkie instead tests
  the launcher once when a container starts and uses proot for the whole container if the test
  fails.
- **The loader and libc are bound over, not put ahead on the library path.** A file bind covers
  programs that name the loader by absolute path and needs no environment variable.
- **The launcher installs a filter of its own.** The proposal relied on Android's filter alone,
  which leaves path calls untrapped and so needed the hook for correctness.

## What it does not do

- **A guest's own seccomp sandbox that traps path calls** (Chromium's, for one) is not supported.
  A filter that only allows or kills is fine.
- **`--kill-on-exit`**: there is no tracer to do it. Selkie kills the process group.
- **Hard links are not atomic.** Two processes linking or unlinking names of one file at the same
  moment can leave its count wrong, as under proot. A link between names
  relative to a directory the guest has no path for is left to the kernel, which refuses it on
  Android (`EPERM`).
- **SysV IPC** (`--sysvipc`) and proot's `PROOT_HOSTNAME`/`uname` rewriting are not provided.
- **`openat2`'s `RESOLVE_*` flags** are not applied.
- **Unix socket names** from `getsockname`, `getpeername`, `recvfrom` and in `sendmsg`/`recvmsg`
  are host paths, not translated.
- **A bad pointer** given as a path faults the process where the kernel would return `EFAULT`.
- **A `vfork` child's `execve`** with more than 24 arguments leaves one small mapping behind in the
  parent each time (the argument list, which the child cannot free after the exec succeeds).
- **32-bit guests** and 32-bit ARM hosts: there is no launcher for them; they use proot.
- **It is not a security boundary.** As under proot, the guest runs with the app's own permissions,
  and a program that makes system calls from the launcher's address range would not be trapped.
- `/proc/<pid>/cmdline` of a guest program has trailing NUL padding where the launcher's longer
  command line was.

## Tests

- `tests/guest-packages.sh`, run by the integration job in a CentOS Stream guest and by Selkie's
  emulator test in an Android app: `dnf install` of Flatpak and its dependencies, `rpm -V` of all of
  it, `dnf remove`, then a Flatpak runtime and app built, installed, run in the sandbox and removed.
- `crates/droidc-launch/tests/guest.rs` runs real programs through the built launcher, plain and
  under the seccomp allowlists of Android 14, 15, 16 and 17
  (`tests/allowlists/`, generated by `tools/bionic-allowlist.py` from bionic's policy files and
  `tools/seccomp-policy-so.py` from a system image). CI runs it on x86-64 and on arm64 runners.
- `crates/droidc-launch/tests/dispatch.rs` calls the dispatcher in-process, call by call.
- `crates/guesthook/tests/preload.rs` loads the hook alone (it must change nothing) and under the
  launcher (answers must match the trap's).
- `crates/elfpatch` and `direct.rs` have unit tests; `tests/ci-integration.sh` runs a real image's
  `rpm` and `dnf` through the launcher from `shell-spec --launcher direct`.

Not tested: a physical device. The Android behaviour rests on the emulator and arm64-kernel spikes
recorded in the proposal.
