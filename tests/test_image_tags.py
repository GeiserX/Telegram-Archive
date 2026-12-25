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
    ("event", "ref", "expected"),
    [
        ("push", "refs/heads/main", []),
        ("push", "refs/tags/v9.9.1", ["9.9"]),
        ("push", "refs/tags/v9.10.0", ["latest", "9", "9.10"]),
        ("push", "refs/tags/v9.14.4", ["9.14"]),
        # A 9.x release after 10.0 still gets latest.
        ("push", "refs/tags/v9.15.0", ["latest", "9", "9.15"]),
        ("push", "refs/tags/v9.14.2", []),
        ("push", "refs/tags/v10.0.0-rc.1", []),
        ("push", "refs/tags/v10.0.0", ["10", "10.0"]),
        ("workflow_dispatch", "refs/tags/v10.0.0", []),
        ("workflow_dispatch", "refs/heads/main", []),
    ],
)
def test_release_aliases(workflow, event, ref, expected, tmp_path):
    step = workflow.split("      - name: Promote the verified digest", 1)[1].split("run: |\n", 1)[1]
    tags = ["9.9.1", "9.10.0", "10.0.0", "11.0.0-rc.1"]
    if ref != "refs/tags/v9.10.0":
        tags += ["9.14.2", "9.14.4", "9.15.0"]
    fake_git = tmp_path / "git"
    fake_git.write_text(
        "#!/bin/sh\nset -eu\n[ \"$*\" = 'ls-remote --refs --tags origin' ]\n"
        + "".join(f"echo 'abc\trefs/tags/v{tag}'\n" for tag in tags)
    )
    fake_git.chmod(0o755)
    docker = tmp_path / "docker"
    docker.write_text("""#!/bin/sh
echo "$*" >> "$CALLS"
echo '{"manifests":[{"platform":{"os":"linux","architecture":"amd64"}},{"platform":{"os":"linux","architecture":"arm64"}}]}'
""")
    docker.chmod(0o755)
    calls = tmp_path / "calls"
    calls.touch()
    subprocess.run(
        ["/bin/bash", "-euo", "pipefail", "-c", textwrap.dedent(step)],
        cwd=WORKFLOWS.parents[1],
        env={
            "PATH": str(tmp_path) + os.pathsep + os.environ["PATH"],
            "GITHUB_EVENT_NAME": event,
            "GITHUB_REF": ref,
            "DOCKER_IMAGE": "repo/image",
            "DIGEST": "sha256:abc",
            "CALLS": str(calls),
        },
        check=True,
    )
    assert calls.read_text().splitlines() == [
        cmd
        for tag in expected
        for cmd in (
            f"buildx imagetools create --tag repo/image:{tag} repo/image@sha256:abc",
            f"buildx imagetools inspect --raw repo/image:{tag}",
        )
    ]


@pytest.mark.parametrize("script", ["exit 1", "echo 'abc\trefs/tags/v9.10.0'"])
def test_cannot_promote_without_a_confirmed_release(tmp_path, script):
    git = tmp_path / "git"
    git.write_text("#!/bin/sh\n" + script + "\n")
    git.chmod(0o755)
    result = subprocess.run(
        ["python3", WORKFLOWS.parent / "scripts/release_aliases.py"],
        env={
            "PATH": str(tmp_path) + os.pathsep + os.environ["PATH"],
            "GITHUB_EVENT_NAME": "push",
            "GITHUB_REF": "refs/tags/v10.0.0",
        },
        capture_output=True,
    )
    assert result.returncode != 0 and not result.stdout


def test_no_automatic_latest_or_unconditional_floating_tags(workflow):
    build = workflow.split("  build-and-push:\n", 1)[1].split("    steps:", 1)[0]
    if "    if:" in build:
        assert "github.ref == 'refs/heads/main'" in build
    metadata = workflow.split("id: meta\n", 1)[1].split("\n      - name:", 1)[0]
    assert "flavor: latest=false" in metadata
    rules = [line.strip() for line in metadata.splitlines() if line.strip().startswith("type=")]
    assert len(rules) == 5
    assert not any("latest" in rule or "{{major}}" in rule for rule in rules)
    assert "type=raw,value=edge,enable=${{ github.event_name == 'push' && github.ref == 'refs/heads/main' }}" in rules
    assert (
        "type=raw,value=${{ inputs.tag }},enable=${{ github.event_name == 'workflow_dispatch' && inputs.tag != '' }}"
        in rules
    )
    build_job, promote = workflow.split("  promote:\n", 1)
    assert "concurrency:" not in build_job
    assert "digest: ${{ steps.build.outputs.digest }}" in build_job
    assert "needs: build-and-push" in promote
    assert "DIGEST: ${{ needs.build-and-push.outputs.digest }}" in promote
    role = "viewer" if "DOCKER_IMAGE: drumsergio/telegram-archive-viewer" in build_job else "backup"
    assert f"group: release-aliases-{role}\n      queue: max" in promote
    assert "release_aliases.py)" not in build_job
    assert promote.index("release_aliases.py)") < promote.index("imagetools create")
    if role == "viewer" and "      - 'telegram_archive/config.py'" in build_job:
        for source in ("telegram_archive/status.py", "scripts/healthcheck_viewer.py"):
            assert f"      - '{source}'" in build_job.split("jobs:", 1)[0]
    assert workflow.index("Verify pushed tags") < workflow.index("Promote the verified digest")


@pytest.mark.parametrize(
    "tag",
    [
        "latest",
        "edge",
        "9",
        "9.14",
        "v9.14.2,latest",
        "v9.14",
        "9.14.2",
        "v9.14.2",
        "v10.0.0-rc.1",
        "v10.0.0-rc.1.build-7",
    ],
)
def test_manual_dispatch_versions(workflow, tag, tmp_path):
    resolve = workflow.split("id: resolve\n", 1)[1].split("run: |\n", 1)[1].split("\n      - uses:", 1)[0]
    resolve = resolve.replace("${{ github.repository }}", "owner/repo").replace("${{ github.sha }}", "main")
    git = tmp_path / "git"
    git.write_text('#!/bin/sh\necho "abc\trefs/tags/$DISPATCH_TAG^{}"\n')
    git.chmod(0o755)
    output = tmp_path / "output"
    result = subprocess.run(
        ["/bin/bash", "-eu", "-c", textwrap.dedent(resolve)],
        env={
            "DISPATCH_TAG": tag,
            "PATH": str(tmp_path) + os.pathsep + os.environ["PATH"],
            "GITHUB_OUTPUT": str(output),
        },
        cwd=tmp_path,
        text=True,
        capture_output=True,
    )
    if tag in {"v9.14.2", "v10.0.0-rc.1", "v10.0.0-rc.1.build-7"}:
        assert result.returncode == 0 and output.read_text().strip() == "sha=abc"
    else:
        assert result.returncode == 1 and "Choose a version tag" in result.stdout
