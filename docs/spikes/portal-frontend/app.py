"""A GTK app that opens one file dialog, with nothing set to make GTK use portals."""

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import GLib, Gtk  # noqa: E402

app = Gtk.Application(application_id="org.example.Bare")


def activate(a):
    window = Gtk.ApplicationWindow(application=a)
    window.present()

    def done(dialog, result):
        print("app: got", dialog.open_finish(result).get_path(), flush=True)
        a.quit()

    def ask():
        Gtk.FileDialog(title="pick").open(window, None, done)
        return False

    def give_up():
        print("app: no answer (GTK drew its own dialog)", flush=True)
        a.quit()
        return False

    GLib.timeout_add(500, ask)
    GLib.timeout_add(6000, give_up)


app.connect("activate", activate)
app.run([])
