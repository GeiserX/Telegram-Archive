"""Checks for README doc links, 9.x tag links, and Docker removal steps (#936, #975, #977, #1011)."""

import re
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
README = ROOT / "README.md"
DOCKER_DOC = ROOT / "docs" / "getting-started" / "docker.md"
UPGRADING_DOC = ROOT / "docs" / "operations" / "upgrading.md"
COMPOSE = ROOT / "docker-compose.yml"


def test_readme_links_use_docs_site_not_relative_docs_paths():
    text = README.read_text(encoding="utf-8")
    relative = re.findall(r"\]\((docs/[^)]+)\)", text)
    assert not relative, f"README.md links relative docs/ paths: {relative}"
    assert "https://geiserx.github.io/Archive-TG/" in text


def test_readme_and_upgrading_link_the_last_9x_files():
    for path in (README, UPGRADING_DOC):
        text = path.read_text(encoding="utf-8")
        assert "blob/v9.16.2/README.md" in text, f"{path.name} missing v9.16.2 README link"
        assert "blob/v9.16.2/docker-compose.yml" in text, f"{path.name} missing v9.16.2 docker-compose.yml link"


def test_docker_removal_section_covers_data_env_and_images():
    text = DOCKER_DOC.read_text(encoding="utf-8")
    match = re.search(r"^## Removing the install\s*\n(.*?)(?=^## |\Z)", text, re.M | re.S)
    assert match, "Missing ## Removing the install section"
    section = match.group(1)
    assert "rm -rf data" in section
    assert ".env" in section
    assert "telegram.env" in section
    assert "docker image rm" in section

    compose = COMPOSE.read_text(encoding="utf-8")
    for name in ("drumsergio/telegram-archive:", "drumsergio/telegram-archive-viewer:"):
        img = re.search(rf"^\s*image:\s*({re.escape(name)}\S+)", compose, re.M)
        assert img, f"Missing {name} in docker-compose.yml"
        assert img.group(1) in section, f"Removing section missing {img.group(1)}"


def test_no_text_names_an_image_that_does_not_exist():
    """The program is archive-tg, but no image has that name."""
    wrong = re.compile(r"(?:drumsergio/)archive-tg|archive-tg(?:-viewer)?`? image|archive-tg(?:-viewer)", re.IGNORECASE)
    root = Path(__file__).resolve().parents[1]
    files = subprocess.run(["git", "ls-files", "-z"], cwd=root, capture_output=True, check=True, text=True).stdout
    found = []
    for name in filter(None, files.split("\0")):
        path = root / name
        if path == Path(__file__).resolve() or not path.is_file():
            continue
        text = path.read_text(encoding="utf-8", errors="ignore")
        found += [f"{name}: {match[0]}" for match in wrong.finditer(text)]
    assert found == []
