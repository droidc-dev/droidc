#!/usr/bin/env python3
"""Asks the desktop portal for the camera (`camera`), to open a link with a choice of apps (`open URI`) or to
keep the screen on (`inhibit`), and stays until that is answered: the portal drops a question whose caller is gone. Prints the response (0 is a
yes)."""

import sys

import gi

gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib

NAME = "org.freedesktop.portal.Desktop"
loop = GLib.MainLoop()
bus = Gio.bus_get_sync(Gio.BusType.SESSION)


def response(_bus, _sender, _path, _interface, _signal, args):
    print(f"response: {args[0]}", flush=True)
    # An inhibitor is answered at once, and held for as long as this stays.
    if sys.argv[1] != "inhibit":
        loop.quit()


bus.signal_subscribe(
    NAME, "org.freedesktop.portal.Request", "Response", None, None, Gio.DBusSignalFlags.NONE, response
)
if sys.argv[1] == "camera":
    interface, method, args = "Camera", "AccessCamera", GLib.Variant("(a{sv})", ({},))
elif sys.argv[1] == "inhibit":
    interface, method, args = "Inhibit", "Inhibit", GLib.Variant("(sua{sv})", ("", 8, {}))
else:
    options = {"ask": GLib.Variant("b", True)}
    interface, method, args = "OpenURI", "OpenURI", GLib.Variant("(ssa{sv})", ("", sys.argv[2], options))
bus.call_sync(
    NAME,
    "/org/freedesktop/portal/desktop",
    f"org.freedesktop.portal.{interface}",
    method,
    args,
    None,
    Gio.DBusCallFlags.NONE,
    15000,
)
GLib.timeout_add_seconds(30, loop.quit)
loop.run()
