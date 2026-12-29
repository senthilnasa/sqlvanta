#!/usr/bin/env python3
"""Make every icon file from icon.svg, and from icon-small.svg up to 32 pixels.

usage: python packaging/icon/make.py [path of Chrome, Edge or Chromium]
Needs a network connection: the website's font, for the logo with the name.
"""
import base64
import json
import re
import shutil
import struct
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
SMALL = 32

# file: (canvas width, height, what to draw)
FILES = {
    "packaging/icon.png": (512, 512, "icon"),
    "packaging/icon-small.png": (512, 512, "small"),
    "packaging/macos/icon.png": (1024, 1024, "mac"),
    "crates/sqlvanta-app/assets/icon.png": (256, 256, "icon"),
    "docs/icon/android-chrome-192x192.png": (192, 192, "icon"),
    "docs/icon/android-chrome-512x512.png": (512, 512, "icon"),
    "docs/icon/apple-touch-icon.png": (180, 180, "full"),
    "docs/icon/favicon-16x16.png": (16, 16, "small"),
    "docs/icon/favicon-32x32.png": (32, 32, "small"),
    "docs/assets/logo.png": (800, 200, "name"),
    "docs/assets/logo_head.png": (500, 500, "icon"),
    "res/logo.png": (800, 200, "name on dark"),
    "res/logo_head.png": (500, 500, "icon"),
}
ICO = {
    "packaging/windows/sqlvanta.ico": (16, 24, 32, 48, 64, 128, 256),
    "docs/icon/favicon.ico": (16, 32, 48),
}

PAGE = """<!doctype html><meta charset="utf-8">
<link rel="stylesheet" href="https://fonts.googleapis.com/css2?family=Outfit:wght@600&display=block">
<body><script>
const jobs = JOBS, art = ART;
const load = s => new Promise((ok, no) => { const i = new Image(); i.onload = () => ok(i); i.onerror = no; i.src = 'data:image/svg+xml;base64,' + s; });
(async () => {
  const img = {}; for (const k in art) img[k] = await load(art[k]);
  const font = (await document.fonts.load('600 100px Outfit', 'SQLvanta')).length;
  const out = {font};
  for (const [name, w, h, what] of jobs) {
    const c = document.createElement('canvas'); c.width = w; c.height = h;
    const g = c.getContext('2d'); g.imageSmoothingQuality = 'high';
    if (what === 'mac') {           // Apple's grid: the tile fills 832 of 1024
      const s = w * 832 / 1024 * 512 / 480; g.drawImage(img.icon, (w - s) / 2, (h - s) / 2, s, s);
    } else if (what.startsWith('name')) {
      if (what !== 'name') { g.fillStyle = '#0b0f19'; g.fillRect(0, 0, w, h); }
      g.drawImage(img.icon, 0, 0, h, h);
      g.font = '600 118px Outfit'; g.textBaseline = 'alphabetic';
      g.fillStyle = '#5cc8f5'; g.fillText('SQL', 226, 140);
      g.fillStyle = '#ffffff'; g.fillText('vanta', 226 + g.measureText('SQL').width, 140);
    } else g.drawImage(img[what], 0, 0, w, h);
    out[name] = c.toDataURL('image/png').split(',')[1];
  }
  document.body.textContent = '@@' + JSON.stringify(out) + '@@';
})().catch(e => document.body.textContent = 'failed: ' + e);
</script>"""


def browser():
    names = ["google-chrome", "chromium", "msedge", "chrome"]
    paths = [
        "C:/Program Files/Google/Chrome/Application/chrome.exe",
        "C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe",
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    ]
    found = sys.argv[1:2] + [shutil.which(n) for n in names] + [p for p in paths if Path(p).exists()]
    return next(f for f in found if f)


def ico(images):
    head, body = struct.pack("<HHH", 0, 1, len(images)), b""
    for size, png in images:
        side = size % 256  # 0 stands for 256
        head += struct.pack("<BBBBHHII", side, side, 0, 0, 1, 32, len(png), 6 + 16 * len(images) + len(body))
        body += png
    return head + body


def main():
    icon = (HERE / "icon.svg").read_text("utf-8")
    # iOS rounds the corners itself and wants no transparency.
    full = icon.replace('<rect x="16" y="16" width="480" height="480" rx="108"', '<rect width="512" height="512"')
    full = re.sub(r'<rect [^>]*stroke="url\(#e\)"[^>]*/>', "", full)
    if full.count('<rect width="512" height="512" fill="url(') != 2 or 'url(#e)' in full:
        sys.exit("icon.svg changed: adapt the drawing without corners")
    art = {"icon": icon, "small": (HERE / "icon-small.svg").read_text("utf-8"), "full": full}
    art = {k: base64.b64encode(v.encode()).decode() for k, v in art.items()}
    jobs = [(name, *spec) for name, spec in FILES.items()]
    sizes = sorted({s for group in ICO.values() for s in group})
    jobs += [(f"ico{s}", s, s, "small" if s <= SMALL else "icon") for s in sizes]
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
        page = Path(tmp, "page.html")
        page.write_text(PAGE.replace("JOBS", json.dumps(jobs), 1).replace("ART", json.dumps(art), 1), "utf-8")
        dom = subprocess.run(
            [browser(), "--headless=new", f"--user-data-dir={tmp}/profile", "--virtual-time-budget=20000", "--dump-dom", page.as_uri()],
            capture_output=True, text=True, encoding="utf-8", timeout=90,
        ).stdout
    found = re.search(r"@@(\{.*\})@@", dom, re.S)
    if not found:
        sys.exit("The browser drew nothing: " + dom[-300:])
    out = json.loads(found[1])
    if not out["font"]:
        sys.exit("The font Outfit could not be loaded")
    png = {k: base64.b64decode(v) for k, v in out.items() if k != "font"}
    for name in FILES:
        (ROOT / name).write_bytes(png[name])
    for name, group in ICO.items():
        (ROOT / name).write_bytes(ico([(s, png[f"ico{s}"]) for s in group]))
    print(f"{len(FILES) + len(ICO)} files written")


if __name__ == "__main__":
    main()
