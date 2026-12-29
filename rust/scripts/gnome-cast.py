"""gnome-cast.py <command...> <node>: lets Mutter record its monitor without the dialog of the portal and runs the
command with the number of the stream. Only inside desktop-test.sh: nobody is asked here."""
import os
import subprocess
import sys

if os.environ.get("WIRE_DESKTOP_LAB") != "1" or not os.path.exists("/run/.containerenv"):
    sys.exit("only inside desktop-test.sh")

from gi.repository import Gio, GLib

NAME = "org.gnome.Mutter.ScreenCast"
bus = Gio.bus_get_sync(Gio.BusType.SESSION)
loop = GLib.MainLoop()


def call(path, kind, method, arguments):
    return bus.call_sync(NAME, path, NAME + kind, method, arguments, None, Gio.DBusCallFlags.NONE, 5000, None)


session = call("/org/gnome/Mutter/ScreenCast", "", "CreateSession", GLib.Variant("(a{sv})", ({},))).unpack()[0]
options = {"cursor-mode": GLib.Variant("u", 1)}
stream = call(session, ".Session", "RecordMonitor", GLib.Variant("(sa{sv})", ("", options))).unpack()[0]
nodes = []


def added(*arguments):
    nodes.append(arguments[5].unpack()[0])
    loop.quit()


bus.signal_subscribe(NAME, NAME + ".Stream", "PipeWireStreamAdded", stream, None, Gio.DBusSignalFlags.NONE, added)
call(session, ".Session", "Start", None)
GLib.timeout_add_seconds(10, loop.quit)
loop.run()
sys.exit(subprocess.call(sys.argv[1:] + [str(nodes[0])]) if nodes else "Mutter made no stream")
