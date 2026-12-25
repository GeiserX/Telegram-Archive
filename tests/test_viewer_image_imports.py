"""The viewer image keeps the old wallpaper mount path working."""

import re
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def test_the_old_wallpaper_mount_path_still_reaches_the_served_static_dir():
    # Compose files mount a wallpaper at /app/src/web/static/<file>, the path
    # documented before the rename. The viewer serves /static from the static
    # directory under VIEWER_WEB_DIR, so the image links the old path
    # to it, or the wallpaper silently 404s after an upgrade.
    dockerfile = (ROOT / "Dockerfile").read_text(encoding="utf-8")
    target = dockerfile.split(" AS viewer\n", 1)[1].split("\nFROM ", 1)[0]
    web = re.search(r"WEB_DIR[= ](\S+)", target)
    assert web, "the viewer image does not say where its page is"
    links = re.findall(r"ln -s (\S+) (\S+)", target)
    assert (f"{web.group(1)}/static", "/app/src/web/static") in links
