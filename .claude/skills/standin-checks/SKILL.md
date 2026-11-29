---
name: standin-checks
description: Check droidc's guest-side pieces against a real running guest - the system-bus stand-ins (login1, polkit, UPower, NetworkManager, hostname1, timedate1, locale1), the cgroup shim under systemd --user, the bwrap/sudo shims, `droidc apps` and the host link. Use when verifying a droidc change on a device, retesting a droidc issue after a Selkie build pins a new droidc, or reviewing a new stand-in before it merges, and whenever someone asks whether a stand-in "works" - unit tests passing is not the same as real clients accepting it.
---

# Checking droidc's stand-ins and shims in a real guest

droidc replaces system daemons with small stand-ins and runs the image's `systemd --user` on
a cgroup shim. Each one is correct only when the *real clients in the image* accept it, and
those clients are stricter and stranger than a `gdbus call` suggests. Every item below is a
way a stand-in looked fine in isolation and failed in use.

Which droidc is in the guest: `droidc --version`. A fix on droidc main reaches users only when
a Selkie build pins it in `droidc.ref`; say which build you tested on.

For screenshots, keyboard input, scale changes and the general QA loop, use the `guest-qa`
skill in droidc-dev/Selkie (`.claude/skills/guest-qa`); its scripts work from any terminal
session in the guest.

## Stand-ins: test with the client, not the interface

For each bus name, run the tool users run and the library apps link, then compare the values
with Android (over `droidc adb shell` when paired).

| Stand-in | Clients to run | Has failed how |
|---|---|---|
| login1 | `loginctl`, `loginctl session-status`, GNOME Settings | `GetAll("")` rejected, no `ListSessionsEx`, "No sessions" |
| UPower | `upower -d`, the shell's battery indicator, Settings > Power | fine on values; `UpdateTime` 0 printed as 1969; no time-to-full |
| NetworkManager | `nmcli general`, `NM.Client.new()` in Python, the shell's network indicator | properties correct but no `ObjectManager` on `/org/freedesktop`, so libnm said "not running" |
| hostname1, timedate1, locale1 | `hostnamectl`, `timedatectl`, `localectl`, Settings > About / Date & Time / Region | absent; Settings showed blank or wrong values |
| PolicyKit1 | `pkexec true`, an app that asks for authorisation | |
| Secret Service (image's gnome-keyring) | `secret-tool store` | no default collection, so a "choose password" prompt blocks the caller |
| portals | `Settings.ReadOne` on `org.freedesktop.portal.Desktop`, called from a session service | refused callers whose `/proc/PID/root` could not be opened under proot |

Rules of thumb:

- libnm, GLib and systemd tools enumerate with `ObjectManager.GetManagedObjects` and
  `Properties.GetAll("")`; serve both.
- A property that is merely absent is usually tolerated. A property with a wrong type or a
  zero timestamp shows up in the UI.
- Check the consumer in the shell and in Settings by screenshot, not only the CLI.

## The cgroup shim under `systemd --user`

The manager believes what `cgroup.procs` and `cgroup.events` say. Races with short-lived
processes are where it breaks, so test with commands that exit immediately:

```
for i in 1 2 3 4 5 6; do timeout 12 systemd-run --user --wait --collect -q -p Type=oneshot true; echo $?; done
```

- All zeros expected. `124` is the hang: look at the unit's directory under `/sys/fs/cgroup`
  while it is stuck (`cgroup.procs` empty but `populated 1` was the signature).
- Repeat with `sleep 1` and with `Type=simple` as controls.
- `Type=notify`: READY from the main process, from a child that stays alive, and from
  `systemd-notify --ready` (a sender that has already exited when the manager looks it up).
- `systemctl --user stop` must kill a `setsid` child; `Restart=on-failure` must restart.
- Timers: set `AccuracySec=100ms` or the default one-minute slack will look like a bug.
- `systemctl --user --failed` in a fresh session, and again after ten minutes (timer-driven
  units such as `systemd-tmpfiles-clean` fail later).
- Which targets were reached: `graphical-session-pre.target` being skipped left
  `xdg-user-dirs` unrun.

## Shims that hand work to the host (`bwrap`, `sudo`, `su`, `pkexec`)

- Always run them under `timeout -k 2 N` with output to a file. A shim waiting on the host
  can ignore SIGTERM and keep a pipe open.
- `bwrap --ro-bind / / true`, then real users of it: `flatpak run --command=true <app>`, and
  a thumbnail via `GnomeDesktop.DesktopThumbnailFactory` (GNOME runs thumbnailers in bwrap,
  so a broken shim silently removes previews in Files).
- Environment crossing the boundary: guest `LD_PRELOAD` and loader variables must not reach
  the host's proot ("CANNOT LINK EXECUTABLE … not found"). Android's crash buffer
  (`logcat -d -b crash`) records every such failure, including ones the session triggers by
  itself at start-up.
- Argument fidelity: empty arguments (`--setenv NAME ""`) and `--args FD` blocks must
  survive unchanged.
- Root: `sudo id`, a nested `sudo sudo id`, and network inside root (`getifaddrs`).

## `droidc apps`, `open`, `adb`

- `droidc apps --json`: for every entry, does the first word of `Exec` exist, is a Flatpak
  app id installed, is `icon.host_path` set. Selkie shows this list to users as launchers.
- `droidc open` and `$BROWSER` open things on the user's Android device. Don't run them in a
  test without saying so first.
- `droidc adb devices` needs Wireless debugging paired; treat it as read-only access to
  someone's device.

## Reporting

File on droidc-dev/droidc with: the droidc commit and Selkie build, the client transcript,
a table of what works and what doesn't with run counts, the cause if you have read the code
(otherwise label it as your reading), and the regression test that would catch it. If a
cheap experiment proves the fix (a few lines of `LD_PRELOAD`, a changed errno), run it and
post the before and after.
