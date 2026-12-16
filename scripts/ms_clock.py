#!/usr/bin/env python3
"""Millisecond clock overlay for glass-to-glass latency measurement.

Draws the current CLOCK_MONOTONIC time (ms, low 20 bits) as 20 black/white boxes
between two pure red markers, redrawn every compositor frame.  Screenshot the
screen while the share viewer shows a copy of this window: latency = value in the
original - value in the copy (see scripts/latency_decode.py).

    python3 scripts/ms_clock.py          (GTK 4, system python)
"""
import time

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gtk  # noqa: E402

BITS, BOX, MARK, PAD = 20, 30, 30, 10
WIDTH, HEIGHT = 2 * PAD + 2 * MARK + BITS * BOX + 2 * PAD, 2 * PAD + BOX


def draw(_area, cr, width, height):
    value = int(time.monotonic() * 1000) & ((1 << BITS) - 1)
    cr.set_source_rgb(0.25, 0.25, 0.25)
    cr.paint()
    x = PAD
    cr.set_source_rgb(1, 0, 0)
    cr.rectangle(x, PAD, MARK, BOX)
    cr.fill()
    x += MARK + PAD
    for bit in range(BITS - 1, -1, -1):
        on = (value >> bit) & 1
        cr.set_source_rgb(*((1, 1, 1) if on else (0, 0, 0)))
        cr.rectangle(x, PAD, BOX, BOX)
        cr.fill()
        x += BOX
    x += PAD
    cr.set_source_rgb(1, 0, 0)
    cr.rectangle(x, PAD, MARK, BOX)
    cr.fill()


def activate(app):
    window = Gtk.ApplicationWindow(application=app, title="wire-ms-clock")
    window.set_default_size(WIDTH, HEIGHT)
    area = Gtk.DrawingArea()
    area.set_draw_func(draw)
    area.add_tick_callback(lambda widget, _clock: (widget.queue_draw(), True)[1])
    window.set_child(area)
    window.present()


if __name__ == "__main__":
    application = Gtk.Application(application_id="dev.wire.msclock")
    application.connect("activate", activate)
    application.run(None)
