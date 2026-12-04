#!/usr/bin/env python3
"""Generate the NSIS wizard bitmaps from the brand mark.

    python tools/make-installer-art.py

Writes two 24-bit BMPs into `crates/mio-app/icons/nsis/`:

* `header.bmp` — 150x57, drawn on the header of every installer page.
* `sidebar.bmp` — 164x314, drawn on the welcome and finish pages.

NSIS wants BMP (it has no PNG support), so the mark is composited onto an
opaque white canvas: the wizard's own pages are white, and a transparent PNG
would arrive as black. 24-bit rather than 32-bit because NSIS's bitmap loader
is old enough that a 32-bit BMP is a risk for no gain — there is no alpha to
keep on a white page anyway.

`logo/` is gitignored (see `tools/make-app-icon.py`), so the two BMPs are the
committed output; this script is only re-run when the mark changes.
"""

from pathlib import Path

from PIL import Image

ROOT = Path(__file__).resolve().parent.parent
SOURCE = ROOT / "logo" / "mio-sound-manager.png"
OUTPUT = ROOT / "crates" / "mio-app" / "icons" / "nsis"

# (file name, canvas size, fraction of the canvas the mark's long side takes,
#  vertical centre as a fraction of the canvas height)
ART = [
    ("header.bmp", (150, 57), 0.70, 0.5),
    ("sidebar.bmp", (164, 314), 0.80, 0.30),
]

PAGE = (255, 255, 255)


def main() -> None:
    mark = Image.open(SOURCE).convert("RGBA")
    # Crop the transparent margin first: counting it as part of the mark would
    # shrink the artwork a second time inside the canvas.
    mark = mark.crop(mark.getbbox())

    OUTPUT.mkdir(parents=True, exist_ok=True)
    for name, (width, height), fill, centre in ART:
        # Fit inside the canvas on *both* axes. Scaling on the long side alone
        # put an 87px-tall mark into a 57px-tall header, which is how the first
        # version of this script drew the mark's bottom off the bitmap.
        scale = min(width * fill / mark.width, height * fill / mark.height)
        drawn = mark.resize(
            (max(1, round(mark.width * scale)), max(1, round(mark.height * scale))),
            Image.LANCZOS,
        )
        canvas = Image.new("RGB", (width, height), PAGE)
        left = (width - drawn.width) // 2
        top = round(height * centre - drawn.height / 2)
        canvas.paste(drawn, (left, max(0, top)), drawn)
        canvas.save(OUTPUT / name, "BMP")
        print(f"{(OUTPUT / name).relative_to(ROOT)}: {width}x{height}, mark {drawn.width}x{drawn.height}")


if __name__ == "__main__":
    main()
