#!/usr/bin/env python3
"""Builds the hosted copy of the player: a static site for Cloudflare Pages
(or any static host) that talks to the servers directly from the browser.

    python3 scripts/build-hosted.py            # writes dist/musiclib/
    cd dist/musiclib && cf deploy .   # cf@latest; Worker name comes from cloudflare.config.ts (musiclib-rs)

The servers are entered in the app on first run and kept in the browser, not
in these files. Each server needs this site's origin in
MUSICLIB_CORS_ORIGINS. Rebuild after `npm --prefix web run build`, so the
generated ui.css is current.
"""
import shutil
import sys
from pathlib import Path

root = Path(__file__).resolve().parent.parent
src = root / "src/bin/server/frontend"
out = Path(sys.argv[1]) if len(sys.argv) > 1 else root / "dist" / "musiclib"

if out.exists():
    shutil.rmtree(out)
(out / "assets").mkdir(parents=True)

for item in src.iterdir():
    if item.name in ("index.html", "manifest.webmanifest", "sw.js"):
        continue
    dest = out / "assets" / item.name
    shutil.copytree(item, dest) if item.is_dir() else shutil.copy2(item, dest)

html = (src / "index.html").read_text()
marker = '<meta charset="utf-8" />'
assert marker in html, "index.html changed: no charset meta to anchor on"
html = html.replace(marker, marker + '\n<meta name="musiclib-hosted" content="1" />', 1)
(out / "index.html").write_text(html)
# The hosted site has no /player route of its own: start at the root.
manifest = (src / "manifest.webmanifest").read_text()
assert '"start_url": "/player"' in manifest, "manifest changed"
(out / "manifest.webmanifest").write_text(manifest.replace('"start_url": "/player"', '"start_url": "/"', 1))
shutil.copy2(src / "sw.js", out / "sw.js")
shutil.copy2(root / "LICENSE", out / "LICENSE.txt")

# No _redirects: Workers static assets don't do rewrites. Instead the Worker
# config below answers unknown routes (/settings on reload) with index.html;
# the service worker does the same once it controls the page.
(out / "cloudflare.config.ts").write_text(
    "export default {\n"
    "  worker: {\n"
    '    name: "musiclib-rs",\n'
    '    compatibilityDate: "2026-12-08",\n'
    '    assets: { notFoundHandling: "single-page-application" },\n'
    "  },\n"
    "};\n"
)
# An (empty) .assetsignore replaces cf's defaults; keep the config off the site.
(out / ".assetsignore").write_text("cloudflare.config.ts\n.cloudflare\n")
(out / "_headers").write_text(
    "/sw.js\n  Cache-Control: no-cache\n"
    "/index.html\n  Cache-Control: no-cache\n"
    "/assets/*\n  Cache-Control: no-cache\n"
    "/*\n  X-Content-Type-Options: nosniff\n  Referrer-Policy: no-referrer\n"
)
print(f"built {out} ({sum(1 for _ in out.rglob('*') if _.is_file())} files)")
