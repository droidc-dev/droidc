"""Stand-ins on the session bus: `mock.py backend` is a portal backend, `mock.py frontend` serves
`org.freedesktop.portal.FileChooser` itself, with no xdg-desktop-portal. Each says who called it."""

import sys

import dbus
import dbus.lowlevel
import dbus.mainloop.glib
import dbus.service
from gi.repository import GLib

PUBLIC = "org.freedesktop.portal."
IMPL = "org.freedesktop.impl.portal."
DESKTOP = "/org/freedesktop/portal/desktop"
PROPS = "org.freedesktop.DBus.Properties"
PICK = {"uris": dbus.Array(["file:///etc/hostname"], signature="s")}

dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()


class Backend(dbus.service.Object):
    @dbus.service.method(IMPL + "FileChooser", in_signature="osssa{sv}", out_signature="ua{sv}")
    def OpenFile(self, _handle, app_id, _parent, title, _options):
        print(f"backend: OpenFile app_id={str(app_id)!r} title={str(title)!r}", flush=True)
        return 0, PICK

    @dbus.service.method(IMPL + "Access", in_signature="osssssa{sv}", out_signature="ua{sv}")
    def AccessDialog(self, _handle, app_id, _parent, title, _subtitle, _body, _options):
        print(f"backend: AccessDialog app_id={str(app_id)!r} title={str(title)!r}", flush=True)
        return 0, {}

    @dbus.service.method(PROPS, in_signature="ss", out_signature="v")
    def Get(self, _interface, _name):
        return dbus.UInt32(4)

    @dbus.service.method(PROPS, in_signature="s", out_signature="a{sv}")
    def GetAll(self, _interface):
        return {"version": dbus.UInt32(4)}


class Frontend(dbus.service.Object):
    @dbus.service.method(
        PUBLIC + "FileChooser", in_signature="ssa{sv}", out_signature="o", sender_keyword="sender"
    )
    def OpenFile(self, _parent, title, options, sender=None):
        print(f"direct: OpenFile title={str(title)!r}", flush=True)
        path = f"{DESKTOP}/request/{sender[1:].replace('.', '_')}/{options['handle_token']}"

        def respond():
            # To the caller alone, as xdg-desktop-portal does: GTK ignored the same signal broadcast.
            m = dbus.lowlevel.SignalMessage(path, PUBLIC + "Request", "Response")
            m.set_destination(sender)
            m.append(dbus.UInt32(0), PICK, signature="ua{sv}")
            bus.send_message(m)
            return False

        GLib.timeout_add(200, respond)
        return dbus.ObjectPath(path)

    @dbus.service.method("org.freedesktop.host.portal.Registry", in_signature="sa{sv}")
    def Register(self, app_id, _options):
        print(f"direct: Register app_id={str(app_id)!r}", flush=True)

    @dbus.service.method(PROPS, in_signature="ss", out_signature="v")
    def Get(self, interface, _name):
        version = {"FileChooser": 4, "Registry": 1}.get(str(interface).rsplit(".", 1)[1])
        if version is None:
            raise dbus.DBusException("no such interface", name="org.freedesktop.DBus.Error.InvalidArgs")
        return dbus.UInt32(version)

    @dbus.service.method(PROPS, in_signature="s", out_signature="a{sv}")
    def GetAll(self, interface):
        return {"version": self.Get(interface, "version")}


if sys.argv[1] == "backend":
    name = dbus.service.BusName(IMPL + "desktop.mock", bus)
    served = Backend(bus, DESKTOP)
else:
    name = dbus.service.BusName(PUBLIC + "Desktop", bus)
    served = Frontend(bus, DESKTOP)
GLib.MainLoop().run()
