#!/usr/bin/env python3
"""The macOS disk image opens to a standalone installer. Needs dmgbuild
and Pillow (release.yml installs them).

  dmg.py OUT.dmg FOLDER   FOLDER holds Install retail.app; the result is plain
                          (bundle.py --dmg puts the installer in front
                          for versions before 1.3.2)
"""

import os
import sys
import tempfile

from PIL import Image, ImageDraw, ImageFont

W, H = 640, 400
APP = "Install retail.app"
ICON = 112


def font(size):
    for path in ("/System/Library/Fonts/SFNS.ttf", "/System/Library/Fonts/Helvetica.ttc"):
        try:
            return ImageFont.truetype(path, size)
        except OSError:
            pass
    return ImageFont.load_default(size)


def background(path, scale):
    w, h = W * scale, H * scale
    img = Image.new("RGB", (w, h))
    d = ImageDraw.Draw(img)
    top, bottom = (250, 251, 253), (232, 236, 243)
    for y in range(h):
        t = y / (h - 1)
        d.line([(0, y), (w, y)], fill=tuple(round(a + (b - a) * t) for a, b in zip(top, bottom)))
    text = "Open Install retail to continue"
    f = font(15 * scale)
    tw = d.textlength(text, font=f)
    d.text(((w - tw) / 2, (H - 72) * scale), text, font=f, fill=(110, 118, 132))
    img.save(path, dpi=(72 * scale, 72 * scale))


def main(argv):
    if len(argv) != 2:
        sys.exit(__doc__)
    out, folder = argv
    app = os.path.join(folder, APP)
    import dmgbuild

    with tempfile.TemporaryDirectory() as tmp:
        bg = os.path.join(tmp, "background.png")
        background(bg, 1)
        background(os.path.join(tmp, "background@2x.png"), 2)
        settings = {
            "format": "UDZO",
            "files": [app],
            "icon": os.path.join(app, "Contents/Resources/retail.icns"),
            "background": bg,
            "window_rect": ((200, 160), (W, H)),
            "default_view": "icon-view",
            "show_status_bar": False,
            "show_tab_view": False,
            "show_toolbar": False,
            "show_pathbar": False,
            "show_sidebar": False,
            "icon_size": ICON,
            "text_size": 13,
            "icon_locations": {APP: (W // 2, 190)},
        }
        dmgbuild.build_dmg(out, "retail", settings=settings)


if __name__ == "__main__":
    main(sys.argv[1:])
