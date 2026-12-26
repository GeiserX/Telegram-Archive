"""Public names may change without moving an existing installation's data."""

import json
import re
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
PRODUCT = "Archive-TG"
REPOSITORY = "GeiserX/Archive-TG"
SITE = "https://geiserx.github.io/Archive-TG/"


def read(path):
    return (ROOT / path).read_text(encoding="utf-8")


def test_upgrade_guide_and_readme_name_the_previous_product_once():
    for path in ["README.md", "docs/operations/upgrading.md"]:
        assert read(path).count(PRODUCT + " (formerly Telegram Archive)") == 1


def test_documentation_publishing_and_package_links_agree():
    docs = tomllib.loads(read("zensical.toml"))["project"]
    assert docs["site_name"] == PRODUCT
    assert docs["site_url"] == SITE
    assert docs["repo_url"] == "https://github.com/" + REPOSITORY
    assert SITE in read("CITATION.cff")
    assert SITE in read(".github/ISSUE_TEMPLATE/config.yml")
    package = tomllib.loads(read("pyproject.toml"))["project"]
    assert package["name"] == "telegram-archive"
    assert package["urls"]["Repository"] == docs["repo_url"]
    # Both commands start the same program. test_wheel.py checks the built wheel.
    commands = re.findall(r"(archive-tg|telegram-archive) = ([\w.:]+)", read("rust/packaging/wheel.py"))
    assert dict(commands) == dict.fromkeys(["archive-tg", "telegram-archive"], "telegram_archive._binary:main")


def test_installed_viewer_keeps_identity_and_uses_new_label_in_every_locale():
    web = Path("web")
    manifest = json.loads(read(web / "static/manifest.json"))
    assert manifest["id"] == manifest["scope"] == manifest["start_url"] == "/"
    assert manifest["name"] == manifest["short_name"] == PRODUCT
    assert f"<title>{PRODUCT}</title>" in read(web / "templates/index.html")
    assert f"title: '{PRODUCT}'" in read(web / "static/sw.js")
    for locale in ("en", "es", "zh-hans", "zh-hant"):
        assert json.loads(read(web / f"static/i18n/{locale}.json"))[PRODUCT] == PRODUCT


def test_pypi_release_ships_the_program_and_the_archive_tg_wrapper():
    release = read(".github/workflows/release.yml")
    wheels = read(".github/workflows/wheels.yml")
    assert "pattern: wheel-*" in release and "check --all-targets dist/*.whl" in release
    assert "python rust/packaging/wheel.py wrapper --out dist" in wheels
    assert "name: wheel-archive-tg" in wheels
    assert "pip install telegram-archive==9.14.2" in wheels
    assert "pip install -U --find-links dist telegram-archive" in wheels
    assert "pip install --find-links dist archive-tg" in wheels
    assert set(re.findall(r"packages-dir: dist/([a-z-]+)", release)) == {"archive-tg", "telegram-archive"}
    for name in ("archive-tg", "telegram-archive"):
        dist = name.replace("-", "_")
        assert f"mv dist/{dist}-*.whl dist/{name}/" in release
    assert "startsWith(github.ref_name" not in release
