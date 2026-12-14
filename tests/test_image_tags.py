# SPDX-License-Identifier: GPL-3.0-or-later
"""Which image names a build publishes to, and when a floating image tag can move.

From 10.0.0 the images are drumsergio/tg-archive and drumsergio/tg-archive-viewer.
Every 10.x build also goes to the old drumsergio/telegram-archive[-viewer] names
with the same digest; 9.x stays on the old names only and v11 drops them.
"""

import hashlib
import json
import os
import re
import shutil
import subprocess
import textwrap
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
WORKFLOWS = ROOT / ".github" / "workflows"
CHECK = ROOT / ".github" / "scripts" / "check_manifest_arches.py"
ALIASES = ROOT / ".github" / "scripts" / "release_aliases.py"

PUBLISH = {
    "docker-publish": ("drumsergio/tg-archive", "drumsergio/telegram-archive"),
    "docker-publish-viewer": ("drumsergio/tg-archive-viewer", "drumsergio/telegram-archive-viewer"),
}
DIGEST = "sha256:" + "a" * 64
PLATFORMS = [
    {"platform": {"os": "linux", "architecture": "amd64"}},
    {"platform": {"os": "linux", "architecture": "arm64"}},
    {"platform": {"os": "unknown", "architecture": "unknown"}},
]
NEVER = "@@matches-no-argument@@"


@pytest.fixture(params=sorted(PUBLISH))
def publish(request):
    return request.param, (WORKFLOWS / f"{request.param}.yml").read_text(encoding="utf-8")


@pytest.fixture
def workflow(publish):
    return publish[1]


def run_block(workflow: str, marker: str) -> str:
    """The shell of the first step whose text contains ``marker``: the block
    scalar after its ``run: |``, up to the first less-indented line."""
    lines = workflow.split(marker, 1)[1].split("run: |\n", 1)[1].splitlines()
    indent = len(lines[0]) - len(lines[0].lstrip())
    body = []
    for line in lines:
        if line.strip() and len(line) - len(line.lstrip()) < indent:
            break
        body.append(line[indent:])
    return "\n".join(body) + "\n"


def workflow_env(workflow: str) -> dict[str, str]:
    """The workflow-level ``env:`` mapping."""
    env = {}
    for line in workflow.split("\nenv:\n", 1)[1].splitlines():
        if not line.startswith("  "):
            break
        key, value = line.strip().split(": ", 1)
        env[key] = value
    return env


def outputs(path: Path) -> dict[str, str]:
    """Parse a GITHUB_OUTPUT file with plain and heredoc entries."""
    result, lines = {}, iter(path.read_text().splitlines())
    for line in lines:
        if "<<" in line and "=" not in line:
            key, end = line.split("<<", 1)
            body = []
            for item in lines:
                if item == end:
                    break
                body.append(item)
            result[key] = "\n".join(body)
        else:
            key, _, value = line.partition("=")
            result[key] = value
    return result


def choose_names(workflow, tmp_path, event, ref, dispatch="", version="10.0.0"):
    work = tmp_path / "work"
    work.mkdir(exist_ok=True)
    (work / "pyproject.toml").write_text(
        f'[project]\nname = "x"\nversion = "{version}"\n\n[tool.x]\nversion = "0.0.1"\n'
    )
    output = tmp_path / "names-output"
    output.write_text("")
    result = subprocess.run(
        ["/bin/bash", "-c", run_block(workflow, "id: names\n")],
        cwd=work,
        env={
            **workflow_env(workflow),
            "PATH": os.environ["PATH"],
            "GITHUB_EVENT_NAME": event,
            "GITHUB_REF": ref,
            "DISPATCH_TAG": dispatch,
            "GITHUB_OUTPUT": str(output),
        },
        text=True,
        capture_output=True,
    )
    return result, outputs(output)


def fake_docker(tmp_path):
    docker = tmp_path / "docker"
    docker.write_text(
        "#!/bin/sh\n"
        'echo "$*" >> "$CALLS"\n'
        "digest=$GOOD\n"
        'case "$*" in *"$BAD"*) digest=sha256:' + "b" * 64 + " ;; esac\n"
        'printf \'{"digest":"%s","manifests":%s}\\n\' "$digest" "$PLATFORMS"\n'
    )
    docker.chmod(0o755)
    calls = tmp_path / "calls"
    calls.write_text("")
    return calls


def fake_git(tmp_path, tags):
    git = tmp_path / "git"
    git.write_text(
        "#!/bin/sh\nset -eu\n[ \"$*\" = 'ls-remote --refs --tags origin' ]\n"
        + "".join(f"echo 'abc\trefs/tags/v{tag}'\n" for tag in tags)
    )
    git.chmod(0o755)


@pytest.mark.parametrize(
    ("event", "ref", "dispatch", "version", "expected"),
    [
        ("push", "refs/tags/v9.14.3", "", "10.0.0", ["legacy"]),
        ("push", "refs/tags/v9.15.0-rc.1", "", "10.0.0", ["legacy"]),
        ("push", "refs/tags/v10.0.0", "", "9.14.2", ["new", "legacy"]),
        ("push", "refs/tags/v10.0.0-rc.1", "", "9.14.2", ["new", "legacy"]),
        ("push", "refs/tags/v10.7.3", "", "10.0.0", ["new", "legacy"]),
        ("push", "refs/tags/v11.0.0", "", "10.0.0", ["new"]),
        ("push", "refs/tags/v12.2.0", "", "10.0.0", ["new"]),
        ("push", "refs/heads/main", "", "10.0.0", ["new", "legacy"]),
        ("push", "refs/heads/main", "", "10.4.0", ["new", "legacy"]),
        ("push", "refs/heads/main", "", "11.0.0", ["new"]),
        ("push", "refs/heads/main", "", "9.14.2", ["legacy"]),
        ("workflow_dispatch", "refs/heads/main", "v9.14.2", "11.0.0", ["legacy"]),
        ("workflow_dispatch", "refs/heads/main", "v10.0.0", "11.0.0", ["new", "legacy"]),
        ("workflow_dispatch", "refs/heads/main", "v11.1.0", "10.0.0", ["new"]),
        ("workflow_dispatch", "refs/heads/main", "", "10.2.0", ["new", "legacy"]),
        ("workflow_dispatch", "refs/heads/main", "", "11.0.0", ["new"]),
    ],
)
def test_image_names_follow_the_release_line(publish, event, ref, dispatch, version, expected, tmp_path):
    name, workflow = publish
    result, out = choose_names(workflow, tmp_path, event, ref, dispatch, version)
    assert result.returncode == 0, result.stdout + result.stderr
    new, legacy = PUBLISH[name]
    names = [{"new": new, "legacy": legacy}[role] for role in expected]
    assert out["list"].split() == names
    assert out["images"].splitlines() == names


@pytest.mark.parametrize(
    ("ref", "version"),
    [("refs/tags/v10", "10.0.0"), ("refs/tags/v010.0.0", "10.0.0"), ("refs/heads/main", "")],
)
def test_image_names_refuse_an_unknown_release_line(workflow, ref, version, tmp_path):
    result, out = choose_names(workflow, tmp_path, "push", ref, version=version)
    assert result.returncode == 1 and "Cannot tell the release line" in result.stdout
    assert out == {}


@pytest.mark.parametrize(
    ("ref", "extra", "aliases", "roles"),
    [
        ("refs/tags/v9.9.1", [], ["9.9"], ["legacy"]),
        ("refs/tags/v9.10.0", None, ["9", "9.10"], ["legacy"]),
        ("refs/tags/v9.14.4", [], ["9.14"], ["legacy"]),
        ("refs/tags/v9.15.0", [], ["9", "9.15"], ["legacy"]),
        ("refs/tags/v9.14.2", [], [], ["legacy"]),
        ("refs/tags/v10.0.0-rc.1", [], [], ["new", "legacy"]),
        ("refs/tags/v10.0.0", [], ["latest", "10", "10.0"], ["new", "legacy"]),
        ("refs/tags/v10.0.1", ["10.0.1", "10.1.0"], ["10.0"], ["new", "legacy"]),
        # A 9.x fix after the rename moves only the 9 lines, only on the old names.
        ("refs/tags/v9.15.1", ["9.15.1", "10.1.0"], ["9", "9.15"], ["legacy"]),
        # v11 owns latest on the new names; the old names keep the last 10.x.
        ("refs/tags/v11.0.0", ["11.0.0"], ["latest", "11", "11.0"], ["new"]),
        # A 10.x fix after v11 moves 10 and 10.1 on both names, never latest.
        ("refs/tags/v10.1.1", ["10.1.0", "10.1.1", "11.0.0"], ["10", "10.1"], ["new", "legacy"]),
        ("refs/tags/v10.0.2", ["10.0.2", "10.1.0", "11.0.0"], ["10.0"], ["new", "legacy"]),
    ],
)
def test_release_aliases_move_together_on_every_name(publish, ref, extra, aliases, roles, tmp_path):
    name, workflow = publish
    result, out = choose_names(workflow, tmp_path, "push", ref)
    assert result.returncode == 0, result.stdout + result.stderr
    new, legacy = PUBLISH[name]
    images = [{"new": new, "legacy": legacy}[role] for role in roles]
    assert out["list"].split() == images
    tags = ["9.9.1", "9.10.0", "10.0.0", "11.0.0-rc.1"]
    if extra is not None:
        tags += ["9.14.2", "9.14.4", "9.15.0", *extra]
    fake_git(tmp_path, tags)
    calls = fake_docker(tmp_path)
    subprocess.run(
        ["/bin/bash", "-c", run_block(workflow, "Promote the verified digest")],
        cwd=ROOT,
        env={
            "PATH": str(tmp_path) + os.pathsep + os.environ["PATH"],
            "GITHUB_EVENT_NAME": "push",
            "GITHUB_REF": ref,
            "DIGEST": DIGEST,
            "IMAGES": out["list"],
            "CALLS": str(calls),
            "GOOD": DIGEST,
            "BAD": NEVER,
            "PLATFORMS": json.dumps(PLATFORMS),
        },
        check=True,
    )
    inspect = "buildx imagetools inspect --format {{json .Manifest}}"
    assert calls.read_text().splitlines() == [f"{inspect} {image}@{DIGEST}" for image in images] + [
        cmd
        for alias in aliases
        for image in images
        for cmd in (
            f"buildx imagetools create --tag {image}:{alias} {image}@{DIGEST}",
            f"{inspect} {image}:{alias}",
        )
    ]


@pytest.mark.parametrize(
    ("bad", "platforms", "moved"),
    [
        # The old name lacks the built digest: nothing moves on either name.
        ("{legacy}@", PLATFORMS, 0),
        # An alias that reads back as another digest stops the run at once.
        ("{legacy}:latest", PLATFORMS, 2),
        ("{new}:10", PLATFORMS, 3),
        # A single-architecture index never becomes an alias.
        (NEVER, PLATFORMS[:1], 0),
    ],
)
def test_promotion_stops_on_digest_or_architecture_drift(publish, bad, platforms, moved, tmp_path):
    name, workflow = publish
    new, legacy = PUBLISH[name]
    fake_git(tmp_path, ["9.15.0", "10.0.0"])
    calls = fake_docker(tmp_path)
    result = subprocess.run(
        ["/bin/bash", "-c", run_block(workflow, "Promote the verified digest")],
        cwd=ROOT,
        env={
            "PATH": str(tmp_path) + os.pathsep + os.environ["PATH"],
            "GITHUB_EVENT_NAME": "push",
            "GITHUB_REF": "refs/tags/v10.0.0",
            "DIGEST": DIGEST,
            "IMAGES": f"{new} {legacy}",
            "CALLS": str(calls),
            "GOOD": DIGEST,
            "BAD": bad.format(new=new, legacy=legacy),
            "PLATFORMS": json.dumps(platforms),
        },
        capture_output=True,
        text=True,
    )
    assert result.returncode != 0
    created = [line for line in calls.read_text().splitlines() if "imagetools create" in line]
    assert len(created) == moved


@pytest.mark.parametrize("digest", ["", DIGEST])
def test_promotion_needs_a_digest_and_names(workflow, digest, tmp_path):
    fake_git(tmp_path, ["10.0.0"])
    calls = fake_docker(tmp_path)
    result = subprocess.run(
        ["/bin/bash", "-c", run_block(workflow, "Promote the verified digest")],
        cwd=ROOT,
        env={
            "PATH": str(tmp_path) + os.pathsep + os.environ["PATH"],
            "GITHUB_EVENT_NAME": "push",
            "GITHUB_REF": "refs/tags/v10.0.0",
            "DIGEST": digest,
            "IMAGES": "",
            "CALLS": str(calls),
            "GOOD": DIGEST,
            "BAD": NEVER,
            "PLATFORMS": json.dumps(PLATFORMS),
        },
    )
    assert result.returncode != 0 and calls.read_text() == ""


@pytest.mark.parametrize(
    ("event", "ref"),
    [
        ("push", "refs/heads/main"),
        ("push", "refs/tags/v10.0.0-rc.1"),
        ("workflow_dispatch", "refs/tags/v10.0.0"),
        ("workflow_dispatch", "refs/heads/main"),
    ],
)
def test_no_alias_outside_a_stable_tag_push(event, ref, tmp_path):
    fake_git(tmp_path, ["10.0.0"])
    result = subprocess.run(
        ["python3", ALIASES],
        env={"PATH": str(tmp_path) + os.pathsep + os.environ["PATH"], "GITHUB_EVENT_NAME": event, "GITHUB_REF": ref},
        capture_output=True,
        text=True,
        check=True,
    )
    assert result.stdout == ""


@pytest.mark.parametrize("script", ["exit 1", "echo 'abc\trefs/tags/v9.10.0'"])
def test_cannot_promote_without_a_confirmed_release(tmp_path, script):
    git = tmp_path / "git"
    git.write_text("#!/bin/sh\n" + script + "\n")
    git.chmod(0o755)
    result = subprocess.run(
        ["python3", ALIASES],
        env={
            "PATH": str(tmp_path) + os.pathsep + os.environ["PATH"],
            "GITHUB_EVENT_NAME": "push",
            "GITHUB_REF": "refs/tags/v10.0.0",
        },
        capture_output=True,
    )
    assert result.returncode != 0 and not result.stdout


@pytest.mark.parametrize(
    ("bad", "ok"),
    [(NEVER, True), ("{legacy}:v10.0.0", False), ("{new}:10.0.0", False)],
)
def test_every_pushed_tag_must_be_the_built_digest(publish, bad, ok, tmp_path):
    name, workflow = publish
    new, legacy = PUBLISH[name]
    tags = [f"{image}:{tag}" for image in (new, legacy) for tag in ("10.0.0", "v10.0.0")]
    calls = fake_docker(tmp_path)
    result = subprocess.run(
        ["/bin/bash", "-c", run_block(workflow, "Verify every pushed tag")],
        cwd=ROOT,
        env={
            "PATH": str(tmp_path) + os.pathsep + os.environ["PATH"],
            "TAGS": "\n".join(tags),
            "DIGEST": DIGEST,
            "CALLS": str(calls),
            "GOOD": DIGEST,
            "BAD": bad.format(new=new, legacy=legacy),
            "PLATFORMS": json.dumps(PLATFORMS),
        },
        capture_output=True,
        text=True,
    )
    assert (result.returncode == 0) is ok, result.stdout
    if ok:
        inspect = "buildx imagetools inspect --format {{json .Manifest}}"
        assert calls.read_text().splitlines() == [f"{inspect} {tag}" for tag in tags]


@pytest.mark.parametrize("matches", [True, False])
def test_historical_rebuild_uses_workflows_digest_check(workflow, tmp_path, matches):
    assert "ref: ${{ github.workflow_sha }}" in workflow and "path: manifest-tools" in workflow
    assert (
        workflow.index("id: build") < workflow.index("path: manifest-tools") < workflow.index("Verify every pushed tag")
    )
    old = tmp_path / CHECK.relative_to(ROOT)
    old.parent.mkdir(parents=True)
    old.write_text("raise SystemExit(0)\n")  # A 9.x checker ignores the digest.
    current = tmp_path / "manifest-tools" / CHECK.relative_to(ROOT)
    current.parent.mkdir(parents=True)
    shutil.copyfile(CHECK, current)
    calls = fake_docker(tmp_path)
    tag = "drumsergio/telegram-archive:v9.14.2"
    result = subprocess.run(
        ["/bin/bash", "-c", run_block(workflow, "Verify every pushed tag")],
        cwd=tmp_path,
        env={
            "PATH": str(tmp_path) + os.pathsep + os.environ["PATH"],
            "TAGS": tag,
            "DISPATCH_TAG": "v9.14.2",
            "DIGEST": DIGEST,
            "CALLS": str(calls),
            "GOOD": DIGEST,
            "BAD": NEVER if matches else tag,
            "PLATFORMS": json.dumps(PLATFORMS),
        },
    )
    assert (result.returncode == 0) is matches


def test_the_verify_gate_refuses_an_empty_digest(workflow, tmp_path):
    calls = fake_docker(tmp_path)
    result = subprocess.run(
        ["/bin/bash", "-c", run_block(workflow, "Verify every pushed tag")],
        cwd=ROOT,
        env={
            "PATH": str(tmp_path) + os.pathsep + os.environ["PATH"],
            "TAGS": "drumsergio/tg-archive:10.0.0",
            "DIGEST": "",
            "CALLS": str(calls),
            "GOOD": DIGEST,
            "BAD": NEVER,
            "PLATFORMS": json.dumps(PLATFORMS),
        },
    )
    assert result.returncode != 0 and calls.read_text() == ""


@pytest.mark.parametrize(
    ("index", "args", "ok"),
    [
        ({"manifests": PLATFORMS}, [], True),
        ({"digest": DIGEST, "manifests": PLATFORMS}, [DIGEST], True),
        ({"digest": "sha256:" + "b" * 64, "manifests": PLATFORMS}, [DIGEST], False),
        ({"manifests": PLATFORMS}, [DIGEST], False),
        ({"digest": DIGEST, "manifests": PLATFORMS}, [""], False),
        ({"digest": DIGEST, "manifests": PLATFORMS[:1]}, [DIGEST], False),
        ({"digest": DIGEST, "manifests": PLATFORMS[1:]}, [], False),
    ],
)
def test_manifest_check(index, args, ok):
    result = subprocess.run(
        ["python3", CHECK, "repo/image:tag", *args],
        input=json.dumps(index),
        capture_output=True,
        text=True,
    )
    assert (result.returncode == 0) is ok, result.stdout


def test_publish_workflow_shape(publish):
    name, workflow = publish
    new, legacy = PUBLISH[name]
    assert workflow_env(workflow) == {"DOCKER_IMAGE": new, "LEGACY_DOCKER_IMAGE": legacy}
    build = workflow.split("  build-and-push:\n", 1)[1].split("    steps:", 1)[0]
    if "    if:" in build:
        assert "github.ref == 'refs/heads/main'" in build
    metadata = workflow.split("id: meta\n", 1)[1].split("\n      - name:", 1)[0]
    assert "images: ${{ steps.names.outputs.images }}" in metadata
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
    assert "images: ${{ steps.names.outputs.list }}" in build_job
    # Names come from the checked-out version and feed the metadata step.
    assert build_job.index("ref: ${{ needs.test.outputs.resolved_sha }}") < build_job.index("id: names")
    assert build_job.index("id: names") < build_job.index("id: meta")
    assert "needs: build-and-push" in promote
    assert "DIGEST: ${{ needs.build-and-push.outputs.digest }}" in promote
    assert "IMAGES: ${{ needs.build-and-push.outputs.images }}" in promote
    role = "viewer" if name.endswith("viewer") else "backup"
    assert f"group: release-aliases-{role}\n      queue: max" in promote
    assert "release_aliases.py)" not in build_job
    assert promote.index("release_aliases.py)") < promote.index("imagetools create")
    # Read-backs carry the digest; a raw read-back has none to compare.
    assert "inspect --raw" not in workflow
    if role == "viewer" and "      - 'telegram_archive/config.py'" in build_job:
        for source in ("telegram_archive/status.py", "scripts/healthcheck_viewer.py"):
            assert f"      - '{source}'" in build_job.split("jobs:", 1)[0]
    assert workflow.index("Verify every pushed tag") < workflow.index("Promote the verified digest")


def test_both_publish_workflows_share_one_names_rule():
    blocks = {
        name: run_block((WORKFLOWS / f"{name}.yml").read_text(encoding="utf-8"), "id: names\n") for name in PUBLISH
    }
    assert len(set(blocks.values())) == 1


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


DEV = (WORKFLOWS / "docker-publish-dev.yml").read_text(encoding="utf-8")


@pytest.mark.parametrize(
    ("version", "backup", "viewer"),
    [
        ("9.14.2", ["drumsergio/telegram-archive:dev"], ["drumsergio/telegram-archive-viewer:dev"]),
        (
            "10.0.0",
            ["drumsergio/tg-archive:dev", "drumsergio/telegram-archive:dev"],
            ["drumsergio/tg-archive-viewer:dev", "drumsergio/telegram-archive-viewer:dev"],
        ),
        ("11.0.0", ["drumsergio/tg-archive:dev"], ["drumsergio/tg-archive-viewer:dev"]),
    ],
)
def test_dev_images_follow_the_same_names_rule(version, backup, viewer, tmp_path):
    result, out = choose_names(DEV, tmp_path, "workflow_dispatch", "refs/heads/main", version=version)
    assert result.returncode == 0, result.stdout + result.stderr
    assert out == {"backup": ",".join(backup), "viewer": ",".join(viewer)}


def test_dev_images_push_each_target_once_to_every_name():
    builds = DEV.split("uses: docker/build-push-action@")[1:]
    assert len(builds) == 2
    # Before the 10.0 switch each role still has its own Python Dockerfile, so
    # only the tags tell the two builds apart.
    assert "tags: ${{ steps.names.outputs.backup }}" in builds[0]
    assert "tags: ${{ steps.names.outputs.viewer }}" in builds[1]
    assert DEV.index("id: names") < DEV.index("uses: docker/build-push-action@")
    assert "platforms: linux/amd64\n" in builds[0] and "platforms: linux/amd64\n" in builds[1]


def test_docker_hub_pages_cover_every_published_name():
    text = (WORKFLOWS / "dockerhub-description.yml").read_text(encoding="utf-8")
    pages = dict(re.findall(r'- repository: (\S+)\n\s+description: "([^"]*)"', text))
    assert set(pages) == {name for pair in PUBLISH.values() for name in pair}
    # Docker Hub refuses a short description over 100 characters.
    assert all(0 < len(description) <= 100 for description in pages.values())
    for new, legacy in PUBLISH.values():
        assert f"Old name of {new}:" in pages[legacy] and "v11" in pages[legacy]
        assert "Old name" not in pages[new]


RC = (WORKFLOWS / "rust-images.yml").read_text(encoding="utf-8")
MANIFEST = '{"manifests":[{"platform":{"os":"linux","architecture":"amd64"}}]}'


def run_rc_publish(tmp_path, version, bad=NEVER):
    for tool, script in {
        "podman": (
            "#!/bin/sh\n"
            'echo "podman $*" >> "$CALLS"\n'
            '[ "$1" != login ] || cat > /dev/null\n'
            'if [ "$1 $2" = "manifest push" ]; then printf \'%s\' "$PUSHED" > "$5"; fi\n'
        ),
        "skopeo": (
            "#!/bin/sh\n"
            'echo "skopeo $*" >> "$CALLS"\n'
            'if [ "$1" = inspect ]; then\n'
            '  case "$3" in *"$BAD"*) printf \'%s \' "$MANIFEST" ;; *) printf \'%s\' "$MANIFEST" ;; esac\n'
            "fi\n"
        ),
        # The architecture filter has its own registry check; this test is about digests.
        "jq": "#!/bin/sh\nexit 0\n",
    }.items():
        path = tmp_path / tool
        path.write_text(script)
        path.chmod(0o755)
    calls = tmp_path / "calls"
    calls.write_text("")
    work = tmp_path / "work"
    work.mkdir()
    result = subprocess.run(
        ["/bin/bash", "-c", run_block(RC, "Publish only the candidate tags")],
        cwd=work,
        env={
            "PATH": str(tmp_path) + os.pathsep + os.environ["PATH"],
            "VERSION": version,
            "DOCKERHUB_USERNAME": "user",
            "DOCKERHUB_TOKEN": "not-a-token",
            "RUNNER_TEMP": str(tmp_path),
            "CALLS": str(calls),
            "MANIFEST": MANIFEST,
            "PUSHED": "sha256:" + hashlib.sha256(MANIFEST.encode()).hexdigest(),
            "BAD": bad,
        },
        capture_output=True,
        text=True,
    )
    moves = [line for line in calls.read_text().splitlines() if " push " in line or " copy " in line]
    return result, moves


@pytest.mark.skipif(shutil.which("sha256sum") is None, reason="sha256sum is part of every Linux runner")
@pytest.mark.parametrize(
    ("version", "roles"),
    [("v9.15.0-rc.1", ["legacy"]), ("v10.0.0-rc.1", ["new", "legacy"]), ("v11.0.0-rc.2", ["new"])],
)
def test_candidate_images_publish_one_digest_under_every_name(version, roles, tmp_path):
    result, moves = run_rc_publish(tmp_path, version)
    assert result.returncode == 0, result.stdout + result.stderr
    pushed = "sha256:" + hashlib.sha256(MANIFEST.encode()).hexdigest()
    expected = []
    for image in ("telegram-archive", "telegram-archive-viewer"):
        suffix = image.removeprefix("telegram-archive")
        names = [{"new": "tg-archive", "legacy": "telegram-archive"}[role] + suffix for role in roles]
        primary = f"docker://docker.io/drumsergio/{names[0]}"
        expected.append(
            f"podman manifest push --all --digestfile {image}.digest localhost/{image}:{version} {primary}:{version}"
        )
        expected += [
            f"skopeo copy --all --preserve-digests {primary}@{pushed} docker://docker.io/drumsergio/{name}:{version}"
            for name in names[1:]
        ]
    assert moves == expected


@pytest.mark.skipif(shutil.which("sha256sum") is None, reason="sha256sum is part of every Linux runner")
@pytest.mark.parametrize(
    ("version", "bad"),
    [
        ("v10.0.0-rc.1", "drumsergio/telegram-archive:"),
        ("v10.0.0-rc.1", "drumsergio/tg-archive-viewer:"),
        ("v10.0.0", NEVER),
        ("10.0.0-rc.1", NEVER),
    ],
)
def test_candidate_publish_stops_on_digest_drift_or_a_bad_version(version, bad, tmp_path):
    result, _ = run_rc_publish(tmp_path, version, bad)
    assert result.returncode != 0
