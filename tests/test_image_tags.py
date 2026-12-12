# SPDX-License-Identifier: GPL-3.0-or-later
"""The backup and viewer must agree on when a floating image tag can move."""

import os
import subprocess
import textwrap
from pathlib import Path

import pytest

WORKFLOWS = Path(__file__).resolve().parents[1] / ".github" / "workflows"


@pytest.fixture(params=["docker-publish", "docker-publish-viewer"])
def workflow(request):
    return (WORKFLOWS / f"{request.param}.yml").read_text(encoding="utf-8")


@pytest.mark.parametrize(
    ("event", "ref", "stable"),
    [
        ("push", "refs/heads/main", False),
        ("push", "refs/tags/v9.14.3", True),
        ("push", "refs/tags/v10.0.0-rc.1", False),
        ("push", "refs/tags/v10.0.0", True),
        ("workflow_dispatch", "refs/tags/v9.14.2", False),
        ("workflow_dispatch", "refs/heads/main", False),
    ],
)
def test_release_aliases(workflow, event, ref, stable, tmp_path):
    step = workflow.split("id: aliases\n", 1)[1].split("run: |\n", 1)[1].split("\n      - name:", 1)[0]
    output = tmp_path / "output"
    subprocess.run(
        ["bash", "-eu", "-c", textwrap.dedent(step)],
        cwd=tmp_path,
        env={"PATH": os.environ["PATH"], "GITHUB_EVENT_NAME": event, "GITHUB_REF": ref, "GITHUB_OUTPUT": str(output)},
        check=True,
    )
    assert output.read_text().strip() == f"stable={str(stable).lower()}"


def test_no_automatic_latest_or_unconditional_floating_tags(workflow):
    metadata = workflow.split("id: meta\n", 1)[1].split("\n      - name:", 1)[0]
    assert "flavor: latest=false" in metadata
    rules = [line.strip() for line in metadata.splitlines() if line.strip().startswith("type=")]
    assert len(rules) == 8
    for prefix in ("raw,value=latest", "semver,pattern={{major}}", "semver,pattern={{major}}.{{minor}}"):
        assert "type=" + prefix + ",enable=${{ steps.aliases.outputs.stable == 'true' }}" in rules
    assert "type=raw,value=edge,enable=${{ github.event_name == 'push' && github.ref == 'refs/heads/main' }}" in rules
    assert (
        "type=raw,value=${{ inputs.tag }},enable=${{ github.event_name == 'workflow_dispatch' && inputs.tag != '' }}"
        in rules
    )


@pytest.mark.parametrize("tag", ["latest", "edge", "9", "9.14", "v9.14.2,latest"])
def test_manual_dispatch_cannot_publish_a_floating_tag(workflow, tag, tmp_path):
    resolve = workflow.split("id: resolve\n", 1)[1].split("run: |\n", 1)[1].split("\n      - uses:", 1)[0]
    # An invalid input must fail before the first Git command, even offline.
    result = subprocess.run(
        ["/bin/bash", "-eu", "-c", textwrap.dedent(resolve)],
        env={"DISPATCH_TAG": tag, "PATH": str(tmp_path)},
        cwd=tmp_path,
        text=True,
        capture_output=True,
    )
    assert result.returncode == 1 and "Choose a version tag" in result.stdout
