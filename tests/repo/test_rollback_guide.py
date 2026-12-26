"""The rollback guide's helper download works in every shell it names."""

import re
from pathlib import Path

GUIDE = Path(__file__).resolve().parents[2] / "docs/operations/upgrading.md"
HELPER = "prepare_viewer_rollback.py"


def _revoke_section():
    text = GUIDE.read_text(encoding="utf-8")
    start = text.index("#### Revoke viewer logins")
    end = text.find("\n### ", start)
    return text[start : end if end != -1 else len(text)]


def _blocks(section, language):
    return re.findall(rf"^```{language}\n(.*?)^```$", section, flags=re.M | re.S)


def _helper_url(section):
    (url,) = {m for block in _blocks(section, "sh") for m in re.findall(rf"https://\S+/{HELPER}", block)}
    return url


def test_windows_shells_named_for_the_native_command_get_a_download_that_works_there():
    section = _revoke_section()
    assert "cmd.exe" in section and "PowerShell" in section
    url = _helper_url(section)
    target = f"..\\ta-rollback\\{HELPER}"

    windows = {"bat": _blocks(section, "bat"), "powershell": _blocks(section, "powershell")}
    assert [len(blocks) for blocks in windows.values()] == [1, 1], "no cmd.exe or PowerShell download block"
    ((cmd,), (powershell,)) = windows.values()
    # cmd.exe has no mkdir -p, and a bare curl in PowerShell 5.1 is Invoke-WebRequest.
    assert "mkdir -p" not in cmd and "/" not in cmd.replace(url, "")
    assert re.search(r"^if not exist \.\.\\ta-rollback mkdir \.\.\\ta-rollback$", cmd, flags=re.M)
    assert f"curl.exe -fsSLo {target} {url}" in cmd

    assert "mkdir -p" not in powershell and "/" not in powershell.replace(url, "")
    assert "New-Item -ItemType Directory -Force ..\\ta-rollback" in powershell
    assert f"curl.exe -fsSLo {target} {url}" in powershell
