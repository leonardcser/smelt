#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["fonttools[woff]>=4.60"]
# ///
"""Writes the web fonts in src/fonts and their stylesheet, src/styles/fonts.css.

    uv run scripts/fonts.py

Each file holds only what the site draws: Latin, the weights in use and no code
ligatures. That makes them small enough to travel inside the stylesheet (see
astro.config.ts), so the first paint has them and no text moves later. Rarer characters stay in the
packages' own files, which load only on pages that have them. Run it again when
a recording shows a new icon.
"""

import hashlib
import io
import json
import re
import urllib.request
from pathlib import Path

from fontTools import subset
from fontTools.ttLib import TTFont
from fontTools.varLib import instancer

WEB = Path(__file__).resolve().parent.parent
FONTS = WEB / "src/fonts"
PACKAGES = WEB / "node_modules/@fontsource-variable"
FEATURES = ["kern", "liga", "mark", "mkmk", "ccmp", "locl", "tnum"]

# Its package leaves out what terminals draw with, so the whole font comes from
# its release.
MONO = "https://raw.githubusercontent.com/JetBrains/JetBrainsMono/v2.304/fonts/variable/JetBrainsMono%5Bwght%5D.ttf"
MONO_SHA256 = "662a196d58f1183bf2d77428b6d5283fe3f45161ab021bea4036bc98e5cac016"
MONO_SYMBOLS = set(map(ord, "←→⇥⌃⌫⏎─│┌┐└┘├┤┬┴┼╌╭╮╯╰▀▄█▌▐●○◆◇■▶▸▼▲✓✗"))
# Each family's package and the weights in use.
FACES = {
    "Funnel Sans": ("funnel-sans", (400, 600)),
    "Funnel Display": ("funnel-display", 500),
    "JetBrains Mono": ("jetbrains-mono", (400, 700)),
}

def reduced(font: TTFont, characters: set[int], weights=None) -> TTFont:
    options = subset.Options()
    options.layout_features = FEATURES
    job = subset.Subsetter(options)
    job.populate(unicodes=characters)
    job.subset(font)
    font.flavor = None
    plain = io.BytesIO()
    font.save(plain)
    plain.seek(0)
    font = TTFont(plain)
    return instancer.instantiateVariableFont(font, {"wght": weights}) if weights else font


def whole_mono() -> TTFont:
    with urllib.request.urlopen(MONO) as response:
        data = response.read()
    if hashlib.sha256(data).hexdigest() != MONO_SHA256:
        raise SystemExit(f"{MONO} is not the file it was")
    return TTFont(io.BytesIO(data))


def write(font: TTFont, name: str) -> None:
    font.flavor = "woff2"
    font.save(FONTS / name)
    print(f"{name}: {(FONTS / name).stat().st_size / 1024:.1f} KB")


def ranges(characters: set[int]) -> str:
    out, run = [], []
    for code in [*sorted(characters), None]:
        if run and code != run[-1] + 1:
            out.append(f"U+{run[0]:X}" + (f"-{run[-1]:X}" if len(run) > 1 else ""))
            run = []
        run.append(code)
    return ", ".join(out)


def face(family: str, src: str, *lines: str) -> str:
    body = "".join(f"  {line};\n" for line in [f'font-family: "{family}"', f"src: {src}", *lines])
    return f"@font-face {{\n{body}}}\n"


def drawn() -> set[int]:
    """The icons in the recordings."""
    files = [*(WEB.parent / "docs/assets").rglob("*.json"), *(WEB / "src/home/sessions").glob("*.json")]
    text = set().union(*(re.findall(r"[\ue000-\uf8ff\U000f0000-\U000ffffd]", file.read_text()) for file in files))
    return {ord(c) for c in text}


def main() -> None:
    css = ["/* Written by scripts/fonts.py. */\n"]
    for family, (package, weights) in FACES.items():
        files = PACKAGES / package / "files"
        unicode = json.loads((PACKAGES / package / "unicode.json").read_text())
        weight = f"{weights[0]} {weights[1]}" if isinstance(weights, tuple) else str(weights)
        for part, characters in unicode.items():
            if part == "latin":
                continue
            src = f'url("@fontsource-variable/{package}/files/{package}-{part}-wght-normal.woff2") format("woff2")'
            css.append(face(family, src, f"font-weight: {weight}", "font-display: swap", f"unicode-range: {characters}"))
        font = TTFont(files / f"{package}-latin-wght-normal.woff2")
        characters, drawn_here = set(font.getBestCmap()), unicode["latin"]
        if family == "JetBrains Mono":
            font = whole_mono()
            characters |= MONO_SYMBOLS
            drawn_here += f",{ranges(MONO_SYMBOLS)}"
        font = reduced(font, characters, weights)
        write(font, f"{package}.woff2")
        src = f'url("../fonts/{package}.woff2") format("woff2")'
        css.append(face(family, src, f"font-weight: {weight}", "font-display: block", f"unicode-range: {drawn_here}"))

    # The icons in use come first. The rest are there for recordings to come.
    every = TTFont(FONTS / "SymbolsNerdFontMono-subset.woff2")
    icons = drawn() & set(every.getBestCmap())
    write(reduced(every, icons), "icons.woff2")
    whole = 'url("../fonts/SymbolsNerdFontMono-subset.woff2") format("woff2")'
    css.append(face("Symbols Nerd Font Mono", whole, "font-display: swap", "unicode-range: U+E000-F8FF, U+F0000-FFFFD"))
    used = 'url("../fonts/icons.woff2") format("woff2")'
    css.append(face("Symbols Nerd Font Mono", used, "font-display: swap", f"unicode-range: {ranges(icons)}"))

    (WEB / "src/styles/fonts.css").write_text("\n".join(css))


if __name__ == "__main__":
    main()
