# SPDX-License-Identifier: GPL-3.0-or-later
"""Which image names a build publishes to, and when a floating image tag can move.

Every release goes to drumsergio/telegram-archive and
drumsergio/telegram-archive-viewer, and to no other repository.
"""

import hashlib
import json
import os
import re
import shutil
import subprocess
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = ROOT / ".github" / "workflows"
CHECK = ROOT / ".github" / "scripts" / "check_manifest_arches.py"
ALIASES = ROOT / ".github" / "scripts" / "release_aliases.py"

PUBLISH = {
    "docker-publish": "drumsergio/telegram-archive",
    "docker-publish-viewer": "drumsergio/telegram-archive-viewer",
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


def test_the_workflows_name_only_the_two_image_repositories():
    names = {
        name
        for path in WORKFLOWS.glob("*.yml")
        for name in re.findall(r"\bdrumsergio/[\w.-]+", path.read_text(encoding="utf-8"))
    }
    assert names == set(PUBLISH.values())


@pytest.mark.parametrize(
    ("ref", "extra", "aliases"),
    [
        ("refs/tags/v9.9.1", [], ["9.9"]),
        ("refs/tags/v9.10.0", None, ["9", "9.10"]),
        ("refs/tags/v9.14.4", [], ["9.14"]),
        ("refs/tags/v9.15.0", [], ["9", "9.15"]),
        ("refs/tags/v9.14.2", [], []),
        ("refs/tags/v10.0.0-rc.1", [], []),
        ("refs/tags/v10.0.0", [], ["latest", "10", "10.0"]),
        ("refs/tags/v10.0.1", ["10.0.1", "10.1.0"], ["10.0"]),
        # A 9.x fix after 10.0 does not take latest back.
        ("refs/tags/v9.15.1", ["9.15.1", "10.1.0"], ["9", "9.15"]),
        # A fix for an older 9.x line moves only its own tag.
        ("refs/tags/v9.14.5", ["9.14.5", "10.1.0"], ["9.14"]),
        # latest waits for LATEST_MAJOR to change, also when 11.0 comes out.
        ("refs/tags/v11.0.0", ["11.0.0"], ["11", "11.0"]),
        ("refs/tags/v10.1.1", ["10.1.0", "10.1.1", "11.0.0"], ["latest", "10", "10.1"]),
        ("refs/tags/v10.0.2", ["10.0.2", "10.1.0", "11.0.0"], ["10.0"]),
    ],
)
def test_release_aliases(publish, ref, extra, aliases, tmp_path):
    name, workflow = publish
    image = PUBLISH[name]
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
            **workflow_env(workflow),
            "CALLS": str(calls),
            "GOOD": DIGEST,
            "BAD": NEVER,
            "PLATFORMS": json.dumps(PLATFORMS),
        },
        check=True,
    )
    inspect = "buildx imagetools inspect --format {{json .Manifest}}"
    assert calls.read_text().splitlines() == [f"{inspect} {image}@{DIGEST}"] + [
        cmd
        for alias in aliases
        for cmd in (
            f"buildx imagetools create --tag {image}:{alias} {image}@{DIGEST}",
            f"{inspect} {image}:{alias}",
        )
    ]


@pytest.mark.parametrize(
    ("tag", "aliases"),
    [
        ("11.0.0", ["latest", "11", "11.0"]),
        ("10.0.1", ["10", "10.0"]),
        ("10.0.0", []),
        ("9.16.3", ["9", "9.16"]),
    ],
)
def test_changing_one_constant_moves_latest(tag, aliases, tmp_path):
    fake_git(tmp_path, ["9.16.3", "10.0.0", "10.0.1", "11.0.0"])
    source = ALIASES.read_text(encoding="utf-8")
    assert source.count("LATEST_MAJOR = 10\n") == 1
    script = tmp_path / ALIASES.name
    script.write_text(source.replace("LATEST_MAJOR = 10\n", "LATEST_MAJOR = 11\n"), encoding="utf-8")
    result = subprocess.run(
        ["python3", script],
        env={
            "PATH": str(tmp_path) + os.pathsep + os.environ["PATH"],
            "GITHUB_EVENT_NAME": "push",
            "GITHUB_REF": f"refs/tags/v{tag}",
        },
        capture_output=True,
        text=True,
        check=True,
    )
    assert result.stdout.split() == aliases


@pytest.mark.parametrize(
    ("bad", "platforms", "moved"),
    [
        # The repository lacks the built digest: nothing moves.
        ("{image}@", PLATFORMS, 0),
        # An alias that reads back as another digest stops the run at once.
        ("{image}:latest", PLATFORMS, 1),
        ("{image}:10", PLATFORMS, 2),
        # A single-architecture index never becomes an alias.
        (NEVER, PLATFORMS[:1], 0),
    ],
)
def test_promotion_stops_on_digest_or_architecture_drift(publish, bad, platforms, moved, tmp_path):
    name, workflow = publish
    image = PUBLISH[name]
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
            **workflow_env(workflow),
            "CALLS": str(calls),
            "GOOD": DIGEST,
            "BAD": bad.format(image=image),
            "PLATFORMS": json.dumps(platforms),
        },
        capture_output=True,
        text=True,
    )
    assert result.returncode != 0
    created = [line for line in calls.read_text().splitlines() if "imagetools create" in line]
    assert len(created) == moved


def test_promotion_needs_a_digest(workflow, tmp_path):
    fake_git(tmp_path, ["10.0.0"])
    calls = fake_docker(tmp_path)
    result = subprocess.run(
        ["/bin/bash", "-c", run_block(workflow, "Promote the verified digest")],
        cwd=ROOT,
        env={
            "PATH": str(tmp_path) + os.pathsep + os.environ["PATH"],
            "GITHUB_EVENT_NAME": "push",
            "GITHUB_REF": "refs/tags/v10.0.0",
            "DIGEST": "",
            **workflow_env(workflow),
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
    [(NEVER, True), ("{image}:v10.0.0", False), ("{image}:10.0.0", False)],
)
def test_every_pushed_tag_must_be_the_built_digest(publish, bad, ok, tmp_path):
    name, workflow = publish
    image = PUBLISH[name]
    tags = [f"{image}:{tag}" for tag in ("10.0.0", "v10.0.0")]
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
            "BAD": bad.format(image=image),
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
            "TAGS": "drumsergio/telegram-archive:10.0.0",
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
    assert workflow_env(workflow) == {"DOCKER_IMAGE": PUBLISH[name]}
    build = workflow.split("  build:\n", 1)[1].split("    steps:", 1)[0]
    assert re.findall(r"^    if: (.*)$", build, re.M) == [
        "github.event_name == 'workflow_dispatch' || startsWith(github.ref, 'refs/tags/')"
        " || github.ref == 'refs/heads/main'"
    ]
    metadata = workflow.split("id: meta\n", 1)[1].split("\n      - name:", 1)[0]
    assert "images: ${{ env.DOCKER_IMAGE }}\n" in metadata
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
    assert build_job.index("ref: ${{ needs.resolve.outputs.resolved_sha }}") < build_job.index("id: meta")
    assert "needs: build-and-push" in promote
    assert "DIGEST: ${{ needs.build-and-push.outputs.digest }}" in promote
    role = "viewer" if name.endswith("viewer") else "backup"
    assert f"group: release-aliases-{role}\n      queue: max" in promote
    assert "release_aliases.py)" not in build_job
    assert promote.index("release_aliases.py)") < promote.index("imagetools create")
    # Read-backs carry the digest; a raw read-back has none to compare.
    assert "inspect --raw" not in workflow
    if role == "viewer":
        assert "      - 'web/**'\n" in workflow.split("jobs:", 1)[0]
    assert workflow.index("Verify every pushed tag") < workflow.index("Promote the verified digest")


def test_each_architecture_builds_on_its_own_runner_without_a_tag(workflow):
    build, join = workflow.split("  build:\n", 1)[1].split("  build-and-push:\n", 1)
    join = join.split("  promote:\n", 1)[0]
    assert re.findall(r"- arch: (\S+)\n\s+runner: (\S+)", build) == [
        ("amd64", "ubuntu-latest"),
        ("arm64", "ubuntu-24.04-arm"),
    ]
    assert "runs-on: ${{ matrix.runner }}\n" in build
    assert "setup-qemu-action" not in workflow
    assert workflow.count("uses: docker/build-push-action@") == 1
    push = build.split("uses: docker/build-push-action@", 1)[1].split("\n      - name:", 1)[0]
    assert "platforms: linux/${{ matrix.arch }}\n" in push
    assert (
        "outputs: type=image,name=${{ env.DOCKER_IMAGE }},push-by-digest=true,name-canonical=true,push=true\n" in push
    )
    assert "labels: ${{ steps.meta.outputs.labels }}\n" in push
    # Only the joined manifest list gets a tag.
    assert "tags:" not in push and "steps.meta.outputs.tags" not in build
    assert push.count("scope=publish-${{ matrix.arch }}") == 2
    # Both jobs read one set of tag rules.
    assert "- &metadata\n" in build and "- *metadata\n" in join
    assert "needs: [resolve, build]\n" in join


def run_join(workflow, tmp_path, digests, tags):
    runner = tmp_path / "runner"
    (runner / "digests").mkdir(parents=True)
    for arch, digest in digests.items():
        (runner / "digests" / arch).write_text(digest + "\n")
    docker = tmp_path / "docker"
    docker.write_text(
        "#!/bin/sh\n"
        'echo "$*" >> "$CALLS"\n'
        '[ "$4" = --metadata-file ] || exit 1\n'
        'printf \'{"containerimage.descriptor":{"digest":"%s"}}\' "$JOINED" > "$5"\n'
    )
    docker.chmod(0o755)
    calls, output = tmp_path / "calls", tmp_path / "output"
    calls.write_text("")
    output.write_text("")
    result = subprocess.run(
        ["/bin/bash", "-c", run_block(workflow, "Join both architectures")],
        env={
            "PATH": str(tmp_path) + os.pathsep + os.environ["PATH"],
            "RUNNER_TEMP": str(runner),
            "GITHUB_OUTPUT": str(output),
            "TAGS": "\n".join(tags),
            "CALLS": str(calls),
            "JOINED": DIGEST,
            **workflow_env(workflow),
        },
        capture_output=True,
        text=True,
    )
    return result, calls.read_text().splitlines(), output.read_text()


AMD64, ARM64 = "sha256:" + "1" * 64, "sha256:" + "2" * 64


def test_all_tags_get_one_list_of_the_two_built_digests(publish, tmp_path):
    name, workflow = publish
    image = PUBLISH[name]
    result, calls, output = run_join(
        workflow, tmp_path, {"amd64": AMD64, "arm64": ARM64}, [f"{image}:10.0.1", f"{image}:v10.0.1"]
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert calls == [
        f"buildx imagetools create --metadata-file {tmp_path}/runner/index.json"
        f" --tag {image}:10.0.1 --tag {image}:v10.0.1 {image}@{AMD64} {image}@{ARM64}"
    ]
    assert output == f"digest={DIGEST}\n"


@pytest.mark.parametrize(
    ("digests", "tags"),
    [
        ({"amd64": AMD64}, ["repo/image:edge"]),
        ({"arm64": ARM64}, ["repo/image:edge"]),
        ({"amd64": AMD64, "arm64": ""}, ["repo/image:edge"]),
        ({"amd64": AMD64, "arm64": "edge"}, ["repo/image:edge"]),
        ({"amd64": AMD64, "arm64": ARM64}, []),
    ],
)
def test_nothing_is_tagged_without_both_digests_and_a_tag(workflow, digests, tags, tmp_path):
    result, calls, output = run_join(workflow, tmp_path, digests, tags)
    assert result.returncode != 0 and calls == [] and output == ""


def test_both_publish_workflows_share_the_registry_steps():
    texts = [(WORKFLOWS / f"{name}.yml").read_text(encoding="utf-8") for name in PUBLISH]
    for step in ("Join both architectures", "Verify every pushed tag", "Promote the verified digest"):
        assert len({run_block(text, step) for text in texts}) == 1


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
        "v9.99.0-rc.1",
        "v08.0.0",
        "v10.0.0",
        "v10.0.0-rc.1",
        "v10.0.0-rc.1.build-7",
        "v11.2.3",
    ],
)
def test_manual_dispatch_versions(workflow, tag, tmp_path):
    resolve = run_block(workflow, "id: resolve\n")
    resolve = resolve.replace("${{ github.repository }}", "owner/repo").replace("${{ github.sha }}", "main")
    git = tmp_path / "git"
    git.write_text('#!/bin/sh\necho "abc\trefs/tags/$DISPATCH_TAG^{}"\n')
    git.chmod(0o755)
    output = tmp_path / "output"
    result = subprocess.run(
        ["/bin/bash", "-eu", "-c", resolve],
        env={
            "DISPATCH_TAG": tag,
            "PATH": str(tmp_path) + os.pathsep + os.environ["PATH"],
            "GITHUB_OUTPUT": str(output),
        },
        cwd=tmp_path,
        text=True,
        capture_output=True,
    )
    if tag.startswith(("v10.", "v11.")):
        assert result.returncode == 0 and output.read_text().strip() == "sha=abc"
        return
    # The 9.x images are built from Python, which only release/9.x has.
    old = tag in {"v9.14.2", "v9.99.0-rc.1", "v08.0.0"}
    assert result.returncode == 1 and not output.exists()
    assert ("from release/9.x" if old else "Choose a version tag") in result.stdout


DEV = (WORKFLOWS / "docker-publish-dev.yml").read_text(encoding="utf-8")


def test_dev_images_push_each_target_once_to_its_repository():
    assert list(workflow_env(DEV).values()) == list(PUBLISH.values())
    builds = DEV.split("uses: docker/build-push-action@")[1:]
    assert len(builds) == 2
    for build, target, variable in zip(
        builds, ("backup", "viewer"), ("DOCKER_IMAGE", "DOCKER_IMAGE_VIEWER"), strict=True
    ):
        assert f"target: {target}\n" in build and f"tags: ${{{{ env.{variable} }}}}:dev\n" in build
        assert "platforms: linux/amd64\n" in build


def test_docker_hub_pages_cover_the_two_repositories():
    text = (WORKFLOWS / "dockerhub-description.yml").read_text(encoding="utf-8")
    pages = re.findall(r'- repository: (\S+)\n\s+description: "([^"]*)"', text)
    assert [name for name, _ in pages] == list(PUBLISH.values())
    # Docker Hub refuses a short description over 100 characters.
    assert all(0 < len(description) <= 100 for _, description in pages)
    assert "Old name" not in text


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
@pytest.mark.parametrize("version", ["v9.15.0-rc.1", "v10.0.0-rc.1", "v11.0.0-rc.2"])
def test_candidate_images_are_pushed_once_to_their_repository(version, tmp_path):
    result, moves = run_rc_publish(tmp_path, version)
    assert result.returncode == 0, result.stdout + result.stderr
    assert moves == [
        f"podman manifest push --all --digestfile {image}.digest localhost/{image}:{version}"
        f" docker://docker.io/drumsergio/{image}:{version}"
        for image in ("telegram-archive", "telegram-archive-viewer")
    ]


@pytest.mark.skipif(shutil.which("sha256sum") is None, reason="sha256sum is part of every Linux runner")
@pytest.mark.parametrize(
    ("version", "bad"),
    [
        ("v10.0.0-rc.1", "drumsergio/telegram-archive:"),
        ("v10.0.0-rc.1", "drumsergio/telegram-archive-viewer:"),
        ("v10.0.0", NEVER),
        ("10.0.0-rc.1", NEVER),
    ],
)
def test_candidate_publish_stops_on_digest_drift_or_a_bad_version(version, bad, tmp_path):
    result, _ = run_rc_publish(tmp_path, version, bad)
    assert result.returncode != 0
