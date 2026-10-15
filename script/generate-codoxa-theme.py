#!/usr/bin/env python3
"""Generates assets/themes/codoxa/codoxa.json (Codoxa Dark and Codoxa Light)
from the bundled One theme, so that a first start does not look like Zed's.

The hue of every coloured thing is rotated (the blue accent becomes a teal),
and the greys of the surfaces are tinted indigo. Luminance is kept (a teal is
made as bright as the blue it replaces), so the contrast of the original theme is too. Colours with a meaning (errors,
warnings, success, version control, the terminal's ANSI palette) keep their hue.

    script/generate-codoxa-theme.py
"""
import colorsys
import json
import os
import re

ROOT = os.path.join(os.path.dirname(__file__), "..")
SOURCE = os.path.join(ROOT, "assets/themes/one/one.json")
TARGET = os.path.join(ROOT, "assets/themes/codoxa/codoxa.json")

HEX = re.compile(r"^#([0-9a-fA-F]{6})([0-9a-fA-F]{2})?$")
# Keys that mean something by their colour: left as they are.
KEEP = (
    "error", "warning", "success", "info", "hint", "created", "deleted", "modified",
    "conflict", "ignored", "renamed", "hidden", "predictive", "unreachable",
    "terminal.ansi", "terminal.bright", "terminal.dim", "version_control",
)
ACCENT_ROTATION = -44 / 360  # blue becomes teal
SURFACE_HUE = {"dark": 252 / 360, "light": 248 / 360}  # indigo
SURFACE_SATURATION = {"dark": (0.07, 0.30), "light": (0.05, 0.22)}  # added, cap


def luminance(red, green, blue):
    """WCAG relative luminance: what contrast is computed from."""
    def linear(channel):
        return channel / 12.92 if channel <= 0.03928 else ((channel + 0.055) / 1.055) ** 2.4
    return 0.2126 * linear(red) + 0.7152 * linear(green) + 0.0722 * linear(blue)


def with_luminance(hue, saturation, target):
    """The colour of this hue and saturation whose luminance is `target`
    (found by bisection on the lightness): turning a blue into a teal keeps
    its contrast with the background only if their luminance is kept."""
    low, high = 0.0, 1.0
    for _ in range(30):
        middle = (low + high) / 2
        if luminance(*colorsys.hls_to_rgb(hue, middle, saturation)) < target:
            low = middle
        else:
            high = middle
    return colorsys.hls_to_rgb(hue, (low + high) / 2, saturation)


def transform(color, appearance):
    match = HEX.match(color)
    if not match:
        return color
    red, green, blue = (int(match.group(1)[i:i + 2], 16) / 255 for i in (0, 2, 4))
    hue, lightness, saturation = colorsys.rgb_to_hls(red, green, blue)
    if saturation < 0.25:
        # A grey: tinted, more where it is a surface than where it is text.
        added, cap = SURFACE_SATURATION[appearance]
        hue = SURFACE_HUE[appearance]
        saturation = min(cap, saturation * 1.6 + added)
    else:
        hue = (hue + ACCENT_ROTATION) % 1.0
    red, green, blue = with_luminance(hue, saturation, luminance(red, green, blue))
    text = "#{:02x}{:02x}{:02x}".format(round(red * 255), round(green * 255), round(blue * 255))
    return text + (match.group(2) or "")


def convert(value, appearance, key=""):
    if isinstance(value, str):
        return value if key.startswith(KEEP) else transform(value, appearance)
    if isinstance(value, list):
        return [convert(item, appearance, key) for item in value]
    if isinstance(value, dict):
        # `syntax`, `players` and the like nest: their keys do not start with
        # the kept prefixes, so the colours inside are transformed.
        return {name: convert(item, appearance, name) for name, item in value.items()}
    return value


def main():
    with open(SOURCE, encoding="utf-8") as file:
        source = json.load(file)
    themes = []
    for theme in source["themes"]:
        appearance = theme["appearance"]
        name = "Codoxa Dark" if appearance == "dark" else "Codoxa Light"
        themes.append({"name": name, "appearance": appearance, "style": convert(theme["style"], appearance)})
    result = {
        "$schema": source.get("$schema", "https://zed.dev/schema/themes/v0.2.0.json"),
        "name": "Codoxa",
        "author": "Codoxa",
        "themes": themes,
    }
    os.makedirs(os.path.dirname(TARGET), exist_ok=True)
    with open(TARGET, "w", encoding="utf-8") as file:
        json.dump(result, file, indent=2, ensure_ascii=False)
        file.write("\n")
    print(f"{TARGET}: {', '.join(theme['name'] for theme in themes)}")


if __name__ == "__main__":
    main()
