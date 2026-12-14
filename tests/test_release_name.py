"""Public names may change without moving an existing installation's data.

The checks that need the 10.0 release switch (the root project name, the
README and upgrade guide wording, and the one-time bridge publish job) join
this file with the switch.
"""

import json
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PRODUCT = "TG Archive"
REPOSITORY = "GeiserX/TG-Archive"
SITE = "https://geiserx.github.io/TG-Archive/"


def read(path):
    return (ROOT / path).read_text(encoding="utf-8")


def test_documentation_and_project_links_agree():
    docs = tomllib.loads(read("zensical.toml"))["project"]
    assert docs["site_name"] == PRODUCT
    assert docs["site_url"] == SITE
    assert docs["repo_url"] == "https://github.com/" + REPOSITORY
    assert SITE in read("CITATION.cff")
    assert SITE in read(".github/ISSUE_TEMPLATE/config.yml")


def test_installed_viewer_keeps_identity_and_uses_new_label_in_every_locale():
    web = Path("telegram_archive/web")
    manifest = json.loads(read(web / "static/manifest.json"))
    assert manifest["id"] == manifest["scope"] == manifest["start_url"] == "/"
    assert manifest["name"] == manifest["short_name"] == PRODUCT
    assert f"<title>{PRODUCT}</title>" in read(web / "templates/index.html")
    assert f"title: '{PRODUCT}'" in read(web / "static/sw.js")
    for locale in ("en", "es", "zh-hans", "zh-hant"):
        assert json.loads(read(web / f"static/i18n/{locale}.json"))[PRODUCT] == PRODUCT
