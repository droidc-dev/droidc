#!/usr/bin/python3
"""A portal backend for notifications, which prints the app each one came from."""

from gi.repository import Gio, GLib

XML = """<node><interface name="org.freedesktop.impl.portal.Notification">
<method name="AddNotification"><arg type="s" direction="in"/><arg type="s" direction="in"/>
<arg type="a{sv}" direction="in"/></method>
<method name="RemoveNotification"><arg type="s" direction="in"/><arg type="s" direction="in"/></method>
<property name="version" type="u" access="read"/>
<property name="SupportedOptions" type="a{sv}" access="read"/>
</interface></node>"""


def called(_bus, _sender, _path, _interface, _method, args, invocation):
    app, note = args.unpack()[:2]
    print(f"{note} from '{app}'", flush=True)
    invocation.return_value(None)


def get(_bus, _sender, _path, _interface, name):
    return GLib.Variant("u", 2) if name == "version" else GLib.Variant("a{sv}", {})


bus = Gio.bus_get_sync(Gio.BusType.SESSION)
bus.register_object(
    "/org/freedesktop/portal/desktop",
    Gio.DBusNodeInfo.new_for_xml(XML).interfaces[0],
    called,
    get,
    None,
)
Gio.bus_own_name_on_connection(
    bus, "org.freedesktop.impl.portal.desktop.test", Gio.BusNameOwnerFlags.NONE, None, None
)
GLib.MainLoop().run()
