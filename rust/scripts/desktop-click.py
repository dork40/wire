"""Answers the dialog that asks what to share, inside desktop-test.sh: picks the first thing in it and agrees.
Through the interface for screen readers (AT-SPI), so no mouse is involved. It refuses to run anywhere else."""
import os
import sys
import time

if os.environ.get("WIRE_DESKTOP_LAB") != "1" or not os.path.exists("/run/.containerenv"):
    sys.exit("only inside desktop-test.sh")

import gi

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi, Gio, GLib

ROLES = {"list item", "check box", "radio button", "toggle button", "push button", "button", "table cell", "icon", "page tab"}
AGREE = ("share", "allow")
# The window of the test, or the monitor that is not there.
WANTED = ("WIRE TEST", "Virtual-", "Meta-", "MetaVendor")


def walk(node, depth=0):
    if node is None or depth > 40:
        return
    yield node
    for index in range(node.get_child_count()):
        try:
            yield from walk(node.get_child_at_index(index), depth + 1)
        except Exception:
            continue


def press(node):
    for index in range(node.get_n_actions()):
        print("  action", node.get_action_name(index), flush=True)
    return node.get_n_actions() > 0 and node.do_action(0)


keys = None
bus = Gio.bus_get_sync(Gio.BusType.SESSION)  # Mutter ends the control when this goes away


def key(name):
    """GNOME's lists can only be used with keys or a mouse. Mutter takes both from programs, for remote control."""
    global keys
    call = lambda path, method, arguments, kind="Session": bus.call_sync(
        "org.gnome.Mutter.RemoteDesktop", path, "org.gnome.Mutter.RemoteDesktop" + (".Session" if kind == "Session" else ""),
        method, arguments, None, Gio.DBusCallFlags.NONE, 5000, None)
    if keys is None:
        keys = call("/org/gnome/Mutter/RemoteDesktop", "CreateSession", None, "").unpack()[0]
        call(keys, "Start", None)
        time.sleep(0.5)
        # GNOME begins with its overview, which takes all keys.
        key("escape")
        time.sleep(1)
    for pressed in (True, False):
        call(keys, "NotifyKeyboardKeysym", GLib.Variant("(ub)", ({"escape": 0xFF1B, "tab": 0xFF09, "space": 0x20, "enter": 0xFF0D}[name], pressed)))


def keyboard(things):
    state = Atspi.StateType
    focused = [(role, name) for node, role, name in things if node.get_state_set().contains(state.FOCUSED)]
    chosen = [name for node, role, name in things if node.get_state_set().contains(state.SELECTED)]
    print("  focused", focused, "chosen", chosen, flush=True)
    if any(role == "list item" for role, _ in focused) and not chosen:
        key("enter")
    else:
        key("tab")


def look(tried):
    desktop = Atspi.get_desktop(0)
    for index in range(desktop.get_child_count()):
        program = desktop.get_child_at_index(index)
        if program is None or "portal" not in (program.get_name() or "").lower():
            continue
        things = [(node, node.get_role_name(), node.get_name() or "") for node in walk(program)]
        useful = [thing for thing in things if thing[1] in ROLES]
        if not useful:
            continue
        print(program.get_name(), [(role, name) for _, role, name in things if name or role in ROLES], flush=True)
        buttons = [thing for thing in useful if "button" in thing[1] and thing[2].lower().replace("_", "").replace("&", "") in AGREE]
        others = [thing for thing in useful if any(name in thing[2] for name in WANTED)] or useful
        for node, _, name in buttons:
            if node.get_state_set().contains(Atspi.StateType.SENSITIVE):
                print("press", name, flush=True)
                return press(node)
        if others:
            node, role, name = others[tried % len(others)]
            print("choose", role, name, press(node), flush=True)
            if node.get_n_actions() == 0:
                keyboard(things)
    return False


for attempt in range(120):
    try:
        if look(attempt):
            print("done", flush=True)
            time.sleep(3)
    except Exception as error:
        print("retry", error, flush=True)
    time.sleep(0.5)
