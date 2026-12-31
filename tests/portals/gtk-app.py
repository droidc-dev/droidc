#!/usr/bin/python3
"""Opens a libadwaita window and exits once it is mapped, saying how long that took and if it is dark."""

import sys
import time

START = time.monotonic()

import gi  # noqa: E402

gi.require_version("Gtk", "4.0")
gi.require_version("Adw", "1")
from gi.repository import Adw, Gtk  # noqa: E402


def activate(app):
    window = Gtk.ApplicationWindow(application=app, title="droidc portals test")

    def mapped(_):
        print(f"mapped after {time.monotonic() - START:.1f}s", flush=True)
        print(f"dark: {Adw.StyleManager.get_default().get_dark()}", flush=True)
        app.quit()

    window.connect("map", mapped)
    window.present()


app = Adw.Application(application_id="dev.droidc.PortalsTest")
app.connect("activate", activate)
sys.exit(app.run([]))
