#!/usr/bin/python3
"""A Flatpak that does what Chromium, Electron and GTK 4 apps need a portal to know them for. `app stay`
prints its results and stays; `app lie` first says it is another app."""

import base64
import os
import subprocess
import sys

import gi

gi.require_version("GdkPixbuf", "2.0")
from gi.repository import GdkPixbuf, Gio, GLib  # noqa: E402

# Two pixels by two, as PNG.
IMAGE = "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAEElEQVR4nGP4z8AARAwQCgAf7gP9i18U1AAAAABJRU5ErkJggg=="
FLATPAK = ("org.freedesktop.portal.Flatpak", "/org/freedesktop/portal/Flatpak", "org.freedesktop.portal.Flatpak")
DESKTOP = ("org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop")


def say(what, check):
    try:
        print(f"{what}: {check()}", flush=True)
    except Exception as e:  # whatever went wrong is the answer
        print(f"{what}: FAILED {e}", flush=True)


def spawned():
    """A sandbox of its own with fewer rights, as Chromium's zygote and glycin's loaders get."""
    out = subprocess.run(
        ["flatpak-spawn", "--sandbox", "sed", "-n", "s/^name=//p", "/.flatpak-info"],
        capture_output=True,
        text=True,
        timeout=20,
    )
    return out.stdout.strip() or f"FAILED {out.stderr.strip()}"


def spawn_started():
    """The pid in the sandbox of a process the portal started, which zypak needs to be one."""
    bus = Gio.bus_get_sync(Gio.BusType.SESSION)
    loop = GLib.MainLoop()
    got = []

    def started(_bus, _sender, _path, _interface, _signal, args):
        got.append(args.unpack())
        loop.quit()

    bus.signal_subscribe(FLATPAK[0], FLATPAK[2], "SpawnStarted", FLATPAK[1], None, 0, started)
    argv = [b"/usr/bin/sleep\0", b"5\0"]
    # 32 and 64: the caller sees the process, and hears of it with the pid it has there.
    args = GLib.Variant("(ayaaya{uh}a{ss}ua{sv})", (b"/\0", argv, {}, {}, 32 | 64, {}))
    pid = bus.call_sync(*FLATPAK, "Spawn", args, None, 0, 20000, None).unpack()[0]
    GLib.timeout_add_seconds(10, loop.quit)
    loop.run()
    return "a pid" if got and got[0][0] == pid and got[0][1] > 0 else f"FAILED {pid} {got}"


def notified():
    bus = Gio.bus_get_sync(Gio.BusType.SESSION)
    note = GLib.Variant("(sa{sv})", (" ".join(sys.argv[1:]), {"title": GLib.Variant("s", "test")}))
    bus.call_sync(*DESKTOP, "org.freedesktop.portal.Notification", "AddNotification", note, None, 0, 20000, None)
    return "sent"


def loaded():
    with open("/tmp/image.png", "wb") as f:
        f.write(base64.b64decode(IMAGE))
    image = GdkPixbuf.Pixbuf.new_from_file("/tmp/image.png")
    return f"{image.get_width()}x{image.get_height()}"


def matched(**env):
    """Whether fontconfig finds a configuration. It says so only on stderr, and matches some font anyway."""
    out = subprocess.run(["fc-match", "sans"], capture_output=True, text=True, timeout=20, env={**os.environ, **env})
    if "Cannot load default config file" in out.stderr:
        return "no configuration"
    return "a configuration" if out.returncode == 0 and not out.stderr else f"FAILED {out.stderr.strip()}"


if sys.argv[1] == "lie":
    with open("/.flatpak-info", encoding="utf-8") as f:
        info = f.read()
    with open("/.flatpak-info", "w", encoding="utf-8") as f:
        f.write(info.replace("org.droidc.One", "org.droidc.Two"))
say("notification", notified)
if sys.argv[1] == "stay":
    say("fonts", matched)
    # The session's own setting, which means nothing in here: that the check above can fail.
    say("session fonts", lambda: matched(FONTCONFIG_FILE=os.environ["SESSION_FONTS"]))
    say("image", loaded)
    say("sandbox", spawned)
    say("started", spawn_started)
    print("done", flush=True)
    GLib.MainLoop().run()
