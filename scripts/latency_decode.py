#!/usr/bin/env python3
"""Decode ms_clock.py copies from screenshots: glass-to-glass latency.

    python scripts/latency_decode.py shot1.png [shot2.png ...]

Finds every red-marker pair, reads the 20 boxes between them, treats the
largest pair as the live clock and the next largest as its copy inside the
share viewer, and prints original - copy in milliseconds (median over shots).
"""
import statistics
import sys

import numpy as np
from PIL import Image

BITS = 20


def blobs(mask):
    """Connected red regions (4-neighbour flood fill on a downsampled mask)."""
    seen = np.zeros_like(mask, dtype=bool)
    found = []
    ys, xs = np.nonzero(mask)
    for y0, x0 in zip(ys, xs):
        if seen[y0, x0]:
            continue
        stack, pixels = [(y0, x0)], []
        seen[y0, x0] = True
        while stack:
            y, x = stack.pop()
            pixels.append((y, x))
            for ny, nx in ((y + 1, x), (y - 1, x), (y, x + 1), (y, x - 1)):
                if 0 <= ny < mask.shape[0] and 0 <= nx < mask.shape[1] and mask[ny, nx] and not seen[ny, nx]:
                    seen[ny, nx] = True
                    stack.append((ny, nx))
        if len(pixels) >= 12:
            arr = np.array(pixels)
            found.append((arr[:, 0].min(), arr[:, 0].max(), arr[:, 1].min(), arr[:, 1].max()))
    return found


def decode(path):
    image = np.asarray(Image.open(path).convert("RGB")).astype(int)
    r, g, b = image[..., 0], image[..., 1], image[..., 2]
    red = (r > 150) & (g < 90) & (b < 90)
    regions = blobs(red)
    clocks = []
    for i, left in enumerate(regions):
        for right in regions[i + 1:]:
            a, c = sorted((left, right), key=lambda box: box[2])
            height = a[1] - a[0] + 1
            same_row = abs((a[0] + a[1]) / 2 - (c[0] + c[1]) / 2) < height / 3
            similar = 0.6 < (c[1] - c[0] + 1) / height < 1.6
            gap = c[2] - a[3]
            if not (same_row and similar and 10 * height < gap < 30 * height):
                continue
            y = int((a[0] + a[1] + c[0] + c[1]) / 4)
            pad = (gap / (BITS + 2 * 10 / 30))  # box width estimate
            start = a[3] + (gap - BITS * pad) / 2
            row = image[y]
            bits = []
            for k in range(BITS):
                x = int(start + (k + 0.5) * pad)
                bits.append(1 if row[x].mean() > 128 else 0)
            value = int("".join(map(str, bits)), 2)
            clocks.append((gap, value))
    clocks.sort(reverse=True)
    if len(clocks) < 2:
        return None
    original, copy = clocks[0][1], clocks[1][1]
    return (original - copy) % (1 << BITS)


if __name__ == "__main__":
    values = [v for v in (decode(p) for p in sys.argv[1:]) if v is not None and v < 2000]
    if not values:
        sys.exit("no clock pairs found")
    print(f"glass-to-glass: median {statistics.median(values):.0f} ms, min {min(values)} ms, max {max(values)} ms, n={len(values)}")
