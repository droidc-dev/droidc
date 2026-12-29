#!/usr/bin/python3
"""Opens a GTK window and exits once it is mapped, saying how long that took."""

import sys
import time

START = time.monotonic()

import gi  # noqa: E402

gi.require_version("Gtk", "4.0")
from gi.repository import Gtk  # noqa: E402


def activate(app):
    window = Gtk.ApplicationWindow(application=app, title="droidc portals test")

    def mapped(_):
        print(f"mapped after {time.monotonic() - START:.1f}s", flush=True)
        app.quit()

    window.connect("map", mapped)
    window.present()


app = Gtk.Application(application_id="dev.droidc.PortalsTest")
app.connect("activate", activate)
sys.exit(app.run([]))
