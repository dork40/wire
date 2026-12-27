#!/usr/bin/env python3
"""wire's own sounds, made from nothing but arithmetic: a plucked steel wire.

    python3 make_sounds.py [output folder]     needs numpy and ffmpeg

Three ringtones (they loop without a seam) and three message pings. No samples, no soundfont, no other
people's music, so the sounds belong to the project and can be shipped with it.
"""
import subprocess
import sys
import wave
from pathlib import Path

import numpy as np

RATE = 48000
RING = 0.2      # ringtones 14 dB below full: a ring goes on for a while, a ping is over at once
NAMES = {n: i for i, n in enumerate("C C# D D# E F F# G G# A A# B".split())}


def hz(note):
    return 440 * 2 ** ((NAMES[note[:-1]] + 12 * (int(note[-1]) + 1) - 69) / 12)


def pluck(f, seconds, bright=1.0, ring=1.0, where=0.18):
    """A string as the sum of its overtones. Stiff steel puts them slightly sharp, and high ones die first."""
    t = np.arange(int(seconds * RATE)) / RATE
    out = np.zeros_like(t)
    for k in range(1, 40):
        fk = f * k * np.sqrt(1 + 0.00018 * k * k)
        if fk > 15000:
            break
        loud = np.sin(np.pi * k * where) / k ** (1.55 - 0.45 * bright)
        out += loud * np.exp(-t * (1.7 + 0.35 * k + 0.028 * k * k) / ring) * np.sin(2 * np.pi * fk * t + k * 0.7)
    noise = np.random.default_rng(int(f)).normal(size=len(t)) * np.exp(-t * 900) * 0.12 * bright   # the finger
    fade = np.minimum(1, t / 0.0012) * np.minimum(1, (seconds - t) / 0.03)
    return (out + noise) * fade


def thump(f, seconds=0.35):
    """The wooden body under the string."""
    t = np.arange(int(seconds * RATE)) / RATE
    return np.sin(2 * np.pi * f * t * (1 + 0.25 * np.exp(-t * 40))) * np.exp(-t * 16) * np.minimum(1, t / 0.002)


def mix(length, notes, loop):
    """notes: (start, sound, loudness, pan -1..1). In a loop the tails run on into the beginning."""
    n = int(length * RATE)
    out = np.zeros((2, n))
    for start, sound, loud, pan in notes:
        for side, gain in enumerate((np.cos((pan + 1) * np.pi / 4), np.sin((pan + 1) * np.pi / 4))):
            for late, much in ((0, 1.0), (0.031 + 0.006 * side, 0.16), (0.067 - 0.008 * side, 0.09)):  # a small room
                at = np.arange(len(sound)) + int((start + late) * RATE)
                if loop:
                    np.add.at(out[side], at % n, sound * loud * gain * much)
                else:
                    keep = at < n
                    out[side][at[keep]] += (sound * loud * gain * much)[keep]
    if not loop:
        out[:, -2880:] *= np.linspace(1, 0, 2880) ** 2      # ends in silence, without a click
    out = np.tanh(out / np.abs(out).max() * 1.2)
    return out / np.abs(out).max() * 0.89


def morse():
    """W I R E in Morse code; every letter has its own string."""
    unit, at, notes = 0.115, 0.0, []
    letters = ((".--", ("D5", "A5", "D6")), ("..", ("B5", "B5")), (".-.", ("A5", "F#6", "A5")), (".", ("D6",)))
    for signs, tones in letters:
        for sign, tone in zip(signs, tones):
            long = sign == "-"
            notes.append((at, pluck(hz(tone), 1.5 if long else 0.7, 1.0, 1.25 if long else 0.7), 1.0 if long else 0.8, 0.15))
            if long:
                notes.append((at, pluck(hz(tone) / 2, 1.5, 0.7), 0.5, -0.25))
            at += unit * (4 if long else 2)
        notes.append((at - unit * 2, thump(170), 0.25, 0))
        at += unit * 2
    return mix(4.6, notes, True)


def tightrope():
    """Quick and bright: a figure that climbs, answered from below."""
    step, notes = 0.142, []
    for bar, (line, low) in enumerate(((("D5", "F#5", "A5", "D6", "A5", "F#6", "E6", None), "D4"),
                                       (("B4", "E5", "G5", "B5", "G5", "E6", "D6", None), "G4"))):
        for i, tone in enumerate(line):
            if tone:
                notes.append(((bar * 9 + i) * step, pluck(hz(tone), 1.1, 1.0, 0.9), 0.72 + 0.28 * (i in (0, 3, 5)), 0.35 * (-1) ** i))
        for i in (0, 3, 6):
            notes.append(((bar * 9 + i) * step, pluck(hz(low), 1.2, 0.6), 0.55, 0))
            notes.append(((bar * 9 + i) * step, thump(150), 0.3, 0))
    return mix(18 * step + 1.1, notes, True)


def evening():
    """Slower and softer, two chords."""
    notes = []
    for at, chord in ((0, ("D4", "A4", "D5", "F#5", "C#6")), (1.9, ("G4", "B4", "D5", "F#5", "A5"))):
        for i, tone in enumerate(chord):
            notes.append((at + i * 0.16, pluck(hz(tone), 2.6, 0.45, 1.8, 0.3), 0.8, -0.4 + 0.2 * i))
        notes.append((at + 1.12, pluck(hz(chord[-1]) * 1.0, 2.2, 0.5, 1.5, 0.3), 0.7, 0.3))
    return mix(4.4, notes, True)


def ping_w():
    """The letter W: short, long, long. The first notes of the Morse ringtone."""
    notes = [(0, pluck(hz("D5"), 0.6, 1, 0.7), 0.7, 0), (0.09, pluck(hz("A5"), 0.8, 1, 0.9), 0.85, 0.1), (0.21, pluck(hz("D6"), 1.0, 1, 1.0), 1, -0.1)]
    return mix(1.2, notes, False)


def ping_two():
    """Two notes, up a fourth."""
    return mix(0.95, [(0, pluck(hz("A5"), 0.7, 0.9, 0.8), 0.8, 0), (0.105, pluck(hz("D6"), 0.85, 0.9, 1.0), 1, 0)], False)


def ping_one():
    """A single muted pluck with its octave."""
    return mix(0.6, [(0, pluck(hz("F#5"), 0.55, 0.7, 0.5), 1, 0), (0.012, pluck(hz("F#6"), 0.4, 0.8, 0.45), 0.55, 0)], False)


def main():
    folder = Path(sys.argv[1] if len(sys.argv) > 1 else ".")
    folder.mkdir(parents=True, exist_ok=True)
    for name, make in (("ring_morse", morse), ("ring_tightrope", tightrope), ("ring_evening", evening),
                       ("ping_w", ping_w), ("ping_two", ping_two), ("ping_one", ping_one)):
        sound = make() * (RING if name.startswith("ring") else 1)
        with wave.open(str(folder / f"{name}.wav"), "wb") as w:
            w.setnchannels(2); w.setsampwidth(2); w.setframerate(RATE)
            w.writeframes((sound.T * 32767).astype("<i2").tobytes())
        loop = ["-metadata", "ANDROID_LOOP=true"] if name.startswith("ring") else []
        subprocess.run(["ffmpeg", "-y", "-loglevel", "error", "-i", folder / f"{name}.wav", "-c:a", "libvorbis", "-q:a", "5",
                        *loop, folder / f"{name}.ogg"], check=True)
        print(f"{name}: {sound.shape[1] / RATE:.2f} s")


if __name__ == "__main__":
    main()
