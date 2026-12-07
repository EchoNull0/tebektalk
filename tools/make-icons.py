#!/usr/bin/env python3
"""Draws the app and notification icons into web/icons/ (needs Pillow).

The PNGs are committed, so building the server does not need this script;
run it only to change the icons.

  icon-192.png, icon-512.png   app icon (rounded square), manifest "any"
  maskable-512.png             full-bleed, bubble inside the safe circle
  apple-touch-icon.png         180x180 full-bleed (iOS rounds the corners)
  badge-96.png                 white bubble on transparent: Android's status
                               bar badge uses only the alpha channel

usage: tools/make-icons.py
"""
import os
import sys

from PIL import Image, ImageDraw

NAVY = (31, 42, 68, 255)  # theme_color in manifest.webmanifest
WHITE = (255, 255, 255, 255)
CLEAR = (0, 0, 0, 0)
OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "web", "icons")
SS = 4  # drawn this many times larger, then scaled down for smooth edges


def bubble(d, size, scale, fill, dots):
    """A speech bubble centred in a size x size canvas, `scale` of its width."""
    w = size * scale
    h = w * 0.72
    x0 = (size - w) / 2
    y0 = (size - h) / 2 - w * 0.05
    d.rounded_rectangle((x0, y0, x0 + w, y0 + h), radius=h * 0.38, fill=fill)
    # Tail at the lower left.
    tx = x0 + w * 0.22
    ty = y0 + h
    d.polygon([(tx, ty - h * 0.2), (tx + w * 0.2, ty - h * 0.05), (tx - w * 0.04, ty + h * 0.26)], fill=fill)
    r = w * 0.065
    cy = y0 + h / 2
    for i in (-1, 0, 1):
        cx = size / 2 + i * w * 0.22
        d.ellipse((cx - r, cy - r, cx + r, cy + r), fill=dots)


def draw(size, rounded, scale, badge=False):
    big = size * SS
    im = Image.new("RGBA", (big, big), CLEAR)
    d = ImageDraw.Draw(im)
    if badge:
        bubble(d, big, scale, WHITE, CLEAR)
    else:
        if rounded:
            d.rounded_rectangle((0, 0, big - 1, big - 1), radius=big * 0.22, fill=NAVY)
        else:
            d.rectangle((0, 0, big, big), fill=NAVY)
        bubble(d, big, scale, WHITE, NAVY)
    return im.resize((size, size), Image.LANCZOS)


def main():
    os.makedirs(OUT, exist_ok=True)
    icons = {
        "icon-192.png": draw(192, True, 0.62),
        "icon-512.png": draw(512, True, 0.62),
        # Maskable: launchers may cut to a circle of 80% diameter.
        "maskable-512.png": draw(512, False, 0.52),
        "apple-touch-icon.png": draw(180, False, 0.6),
        "badge-96.png": draw(96, False, 0.86, badge=True),
    }
    for name, im in icons.items():
        # No metadata, so the same Pillow writes the same bytes.
        im.save(os.path.join(OUT, name), optimize=True)
        print(name, im.size, file=sys.stderr)


if __name__ == "__main__":
    main()
