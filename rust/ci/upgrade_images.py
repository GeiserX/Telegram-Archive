# SPDX-License-Identifier: GPL-3.0-or-later
"""CI glue for ``rust.parity.upgrade.images``: shard plan, source trust, and verdict checks.

The upgrade workflow runs the image driver once per shard of ``images.json``. This
helper is the only place that decides what the workflow treats as success:

``plan``       split the matrix into shards; refuse a matrix of the wrong size.
``trust``      before any source build, resolve each null tag of a shard and require
               the pinned revision from ``upgrade-source-pins.json``.
``verify``     after the driver, check one shard's evidence independently of the
               driver's exit status and of its own ``passed`` flag.
``aggregate``  after every shard, re-verify all evidence and require that the shards
               together cover every tag of the matrix exactly once.

Standard library only. It never contacts a service, reads credentials or starts Docker.
Exit status: 0 only when the check holds; 1 when it does not; 2 on bad usage.
"""

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
from pathlib import Path

SCHEMA = "ta-upgrade-images/1"
TAG = re.compile(r"v\d+\.\d+\.\d+")
DIGEST = re.compile(r"sha256:[0-9a-f]{64}")
OBJECT = re.compile(r"[0-9a-f]{40}|[0-9a-f]{64}")
HEX64 = re.compile(r"[0-9a-f]{64}")
SHARD = re.compile(r"\d{2}")
ARTIFACT = re.compile(r"upgrade-shard-(\d{2})-attempt-(\d+)")
BACKENDS = ["postgres", "sqlite"]
# Every section compare.py writes with --viewer. The viewer sections prove the
# native viewer really ran; a report without them is not a pass.
SECTIONS = {
    "migrations",
    "python-vs-rust",
    "media-unchanged",
    "viewer-after-migrations",
    "rust-repeat",
    "python-opens-rust",
    "viewer-after-reopen",
}
# The published 9.14.2 image also starts on a Rust-upgraded archive and must
# refuse or change nothing (compare.py --published-9, run by images.py).
PUBLISHED_9_TAG = "v9.14.2"
PUBLISHED_9_SECTION = "published-9-start"
DRIVER_FILES = {
    "driver": "rust/parity/upgrade/images.py",
    "seed": "rust/parity/upgrade/seed.py",
    "compare": "rust/parity/upgrade/compare.py",
}


class Refused(Exception):
    """The evidence does not prove a pass."""


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def read_json(path: Path):
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        raise Refused(f"cannot read {path}: {error}") from error


def load_matrix(path: Path) -> dict[str, str | None]:
    matrix = read_json(path)
    if not isinstance(matrix, dict) or not matrix:
        raise Refused(f"{path} must be a non-empty JSON object")
    for tag, digest in matrix.items():
        if not TAG.fullmatch(tag) or not (digest is None or (isinstance(digest, str) and DIGEST.fullmatch(digest))):
            raise Refused(f"{path}: bad entry {tag!r}: {digest!r}")
    return matrix


def load_pins(path: Path, matrix: dict[str, str | None]) -> dict[str, str]:
    """Pins for exactly the tags the matrix builds from git, no more and no fewer."""
    pins = read_json(path)
    if not isinstance(pins, dict):
        raise Refused(f"{path} must be a JSON object")
    pins = {k: v for k, v in pins.items() if not k.startswith("_")}
    for tag, sha in pins.items():
        if not isinstance(sha, str) or not OBJECT.fullmatch(sha):
            raise Refused(f"{path}: bad pin {tag!r}: {sha!r}")
    built = {tag for tag, digest in matrix.items() if digest is None}
    if set(pins) != built:
        raise Refused(f"{path} pins {sorted(pins)}, but the matrix builds {sorted(built)} from git")
    return pins


def split_tags(value: str) -> list[str]:
    tags = [t for t in re.split(r"[\s,]+", value.strip()) if t]
    if not tags or len(tags) != len(set(tags)):
        raise Refused(f"bad tag list {value!r}")
    return tags


# ---------------------------------------------------------------------------
# plan
# ---------------------------------------------------------------------------


def plan(matrix: dict, size: int, expect: int) -> dict:
    tags = list(matrix)
    if len(tags) != expect:
        raise Refused(f"the matrix has {len(tags)} tags; the workflow expects {expect}")
    if size < 1:
        raise Refused("shard size must be positive")
    shards = [tags[i : i + size] for i in range(0, len(tags), size)]
    if len(shards) > 99:
        raise Refused("more than 99 shards")
    return {"include": [{"shard": f"{n:02}", "tags": " ".join(group)} for n, group in enumerate(shards, 1)]}


# ---------------------------------------------------------------------------
# trust
# ---------------------------------------------------------------------------


def git(repo: Path, *argv: str) -> str | None:
    proc = subprocess.run(["git", "-C", str(repo), *argv], capture_output=True, text=True, timeout=60, check=False)
    out = proc.stdout.strip()
    return out if proc.returncode == 0 and OBJECT.fullmatch(out) else None


def trusted_commits(repo: Path, pins: dict[str, str], tags: list[str]) -> dict[str, str]:
    """Commit of each pinned tag, only when the local tag still names the pinned object."""
    commits = {}
    for tag in tags:
        if tag not in pins:
            continue
        ref = f"refs/tags/{tag}"
        named = git(repo, "rev-parse", "--verify", "--quiet", ref)
        commit = git(repo, "rev-parse", "--verify", "--quiet", f"{ref}^{{commit}}")
        if named is None or commit is None:
            raise Refused(f"{ref} is missing; the checkout needs the full tag history (fetch-depth: 0)")
        # A pin may name the tag object or the commit; both fix the tree that gets built.
        if pins[tag] not in (named, commit):
            raise Refused(f"{ref} is {named} (commit {commit}); the pinned revision is {pins[tag]}")
        commits[tag] = commit
    return commits


# ---------------------------------------------------------------------------
# verify
# ---------------------------------------------------------------------------


def check_report(report: dict, rust_sha: str, tag: str = "") -> list[str]:
    problems = []
    required = SECTIONS | ({PUBLISHED_9_SECTION} if tag == PUBLISHED_9_TAG else set())
    if report.get("telegram_archive") != "9.14.2":
        problems.append("migration and rollback must run on Python 9.14.2")
    if report.get("passed") is not True:
        problems.append("report.passed is not true")
    if "error" in report:
        problems.append("report has an error")
    if (report.get("rust") or {}).get("sha256") != rust_sha:
        problems.append("report names a different Rust binary")
    backends = report.get("backends")
    if not isinstance(backends, dict) or sorted(backends) != BACKENDS:
        return problems + [f"report covers {sorted(backends or {})}, expected {BACKENDS}"]
    for backend, outcome in backends.items():
        sections = outcome.get("sections") if isinstance(outcome, dict) else None
        if not isinstance(sections, dict):
            problems.append(f"{backend}: no sections")
            continue
        if outcome.get("failed") is not False:
            problems.append(f"{backend}: failed is not false")
        missing = required - sections.keys()
        if missing:
            problems.append(f"{backend}: missing sections {sorted(missing)}")
        for name, part in sections.items():
            if not isinstance(part, dict) or part.get("passed") is not True or part.get("findings") != []:
                problems.append(f"{backend} {name}: not a clean pass")
    return problems


def check_shard(
    shard: Path,
    tags: list[str],
    matrix: dict[str, str | None],
    commits: dict[str, str],
    repo: Path,
    rust_sha: str,
    viewer_sha: str,
) -> list[str]:
    """Every reason this shard's evidence is not a complete pass of exactly ``tags``."""
    problems = []
    exit_file = shard / "driver-exit"
    try:
        code = exit_file.read_text(encoding="utf-8").strip()
    except OSError:
        code = None
    if code != "0":
        problems.append(f"driver exit status is {code!r}, not '0'")

    out = shard / "images"
    summary = read_json(out / "summary.json")
    if summary.get("schema") != SCHEMA:
        problems.append(f"summary schema {summary.get('schema')!r}")
    if summary.get("selected") != tags:
        problems.append(f"summary selected {summary.get('selected')}, expected {tags}")
    if summary.get("complete") is not True or summary.get("passed") is not True:
        problems.append("summary is not complete and passed")
    if summary.get("counts") != {"pass": len(tags), "fail": 0, "error": 0}:
        problems.append(f"summary counts {summary.get('counts')}")
    if (summary.get("rust") or {}).get("sha256") != rust_sha:
        problems.append("summary names a different Rust binary")
    if (summary.get("viewer") or {}).get("sha256") != viewer_sha:
        problems.append("summary names a different viewer binary")
    files = summary.get("files") or {}
    if files.get("matrix") != sha256(repo / "rust/parity/upgrade/images.json"):
        problems.append("summary used a different images.json")
    for key, relative in DRIVER_FILES.items():
        if files.get(key) != sha256(repo / relative):
            problems.append(f"summary used a different {relative}")

    results = summary.get("results")
    if not isinstance(results, list) or [r.get("tag") for r in results] != tags:
        return problems + ["summary results do not list exactly the shard's tags"]
    viewer_path = (summary.get("viewer") or {}).get("path")
    for result in results:
        problems += [
            f"{result['tag']}: {p}" for p in check_tag(result, out, matrix, commits, rust_sha, viewer_path, viewer_sha)
        ]
    return problems


def check_tag(
    result: dict, out: Path, matrix: dict, commits: dict, rust_sha: str, viewer_path, viewer_sha: str
) -> list[str]:
    tag = result["tag"]
    problems = []
    if result.get("status") != "pass":
        problems.append(f"status {result.get('status')!r}")
    if result.get("error") or result.get("problems"):
        problems.append("error or problems recorded")
    image = result.get("image") or {}
    digest = matrix[tag]
    if digest is not None:
        if (
            image.get("source") != "registry"
            or image.get("digest") != digest
            or image.get("verified_digest") is not True
        ):
            problems.append("image is not the verified pinned digest")
    elif image.get("source") != "git" or tag not in commits or image.get("commit") != commits[tag]:
        problems.append("source build is not the trusted tag commit")

    compare = result.get("compare") or {}
    if compare.get("returncode") != 0:
        problems.append(f"compare exit {compare.get('returncode')}")
    steps = [s for s in result.get("steps") or [] if s.get("step") == "compare"]
    argv = steps[0].get("argv") if len(steps) == 1 else None
    if not argv or "--viewer" not in argv or argv[argv.index("--viewer") + 1 :][:1] != [viewer_path]:
        problems.append("compare did not run with the shard's --viewer")
    if argv and "--published-9-command" in argv:
        problems.append("compare ran a red-control command for the 9.14.2 start")
    report_path = out / tag / "compare.json"
    if not report_path.is_file():
        return problems + ["no compare.json"]
    if sha256(report_path) != compare.get("report_sha256"):
        problems.append("compare.json differs from the recorded report")
    report = read_json(report_path)
    problems += check_report(report, rust_sha, tag)
    if report.get("viewer_sha256") != viewer_sha:
        problems.append("report names a different viewer binary")
    seed_sha = (result.get("seed") or {}).get("sqlite", {}).get("sha256")
    if not HEX64.fullmatch(seed_sha or "") or report.get("sqlite_source_sha256") != seed_sha:
        problems.append("report does not match the seeded SQLite fixture")
    # images.py gives each tag a distinct working directory. The report
    # records its resolved path, so checking the suffix also works on macOS.
    if Path(report.get("workdir") or "").parts[-2:] != (tag, "compare"):
        problems.append("report belongs to a different release directory")
    result_file = out / tag / "result.json"
    if not result_file.is_file() or read_json(result_file) != result:
        problems.append("result.json is missing or differs from the summary")
    return problems


# ---------------------------------------------------------------------------
# aggregate
# ---------------------------------------------------------------------------


def latest_attempts(root: Path) -> dict[str, Path]:
    latest: dict[str, tuple[int, Path]] = {}
    for path in sorted(root.iterdir()):
        found = ARTIFACT.fullmatch(path.name)
        if path.is_dir() and found:
            shard, attempt = found.group(1), int(found.group(2))
            if shard not in latest or attempt > latest[shard][0]:
                latest[shard] = (attempt, path)
    return {shard: path for shard, (_, path) in latest.items()}


def aggregate(args, matrix, pins) -> tuple[list[str], list[str]]:
    planned = json.loads(args.plan)["include"]
    shards = {item["shard"]: split_tags(item["tags"]) for item in planned}
    expected = plan(matrix, args.size, args.expect)["include"]
    if planned != expected:
        raise Refused("the shard plan differs from the matrix")
    covered = [t for tags in shards.values() for t in tags]
    if sorted(covered) != sorted(matrix) or len(covered) != len(set(covered)):
        raise Refused("the shards do not cover every matrix tag exactly once")
    commits = trusted_commits(args.repo, pins, list(matrix))
    found = latest_attempts(args.artifacts)
    problems, rows = [], []
    for shard, tags in shards.items():
        if shard not in found:
            problems.append(f"shard {shard}: no evidence artifact")
            rows += [f"| {t} | {shard} | missing |" for t in tags]
            continue
        try:
            issues = check_shard(found[shard], tags, matrix, commits, args.repo, args.rust_sha, args.viewer_sha)
        except Exception as error:  # malformed evidence is a refusal, and every shard still gets checked
            issues = [f"{type(error).__name__}: {error}"]
        problems += [f"shard {shard} ({found[shard].name}): {p}" for p in issues]
        rows += [f"| {t} | {shard} | {'pass' if not issues else 'NOT PASSED'} |" for t in tags]
    return problems, rows


# ---------------------------------------------------------------------------
# Entry point
# ---------------------------------------------------------------------------


def parse(argv: list[str]):
    parser = argparse.ArgumentParser(prog="python3 rust/ci/upgrade_images.py")
    parser.add_argument("--repo", type=Path, default=Path.cwd())
    parser.add_argument("--pins", type=Path, default=Path("rust/ci/upgrade-source-pins.json"))
    parser.add_argument("--size", type=int, default=4, help="tags per shard")
    parser.add_argument("--expect", type=int, required=True, help="tags the matrix must hold")
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("plan")
    trust = sub.add_parser("trust")
    trust.add_argument("--tags", required=True)
    trust.add_argument("--write", type=Path, required=True)
    verify = sub.add_parser("verify")
    verify.add_argument("--tags", required=True)
    verify.add_argument("--shard-dir", type=Path, required=True)
    verify.add_argument("--rust-sha", required=True)
    verify.add_argument("--viewer-sha", required=True)
    agg = sub.add_parser("aggregate")
    agg.add_argument("--plan", required=True, help="the plan job's JSON output")
    agg.add_argument("--artifacts", type=Path, required=True)
    agg.add_argument("--rust-sha", required=True)
    agg.add_argument("--viewer-sha", required=True)
    args = parser.parse_args(argv)
    args.repo = args.repo.resolve()
    if not args.pins.is_absolute():
        args.pins = args.repo / args.pins
    for name in ("rust_sha", "viewer_sha"):
        if hasattr(args, name) and not HEX64.fullmatch(getattr(args, name)):
            parser.error(f"--{name.replace('_', '-')} must be a sha256 hex digest")
    return args


def main(argv: list[str] | None = None) -> int:
    args = parse(sys.argv[1:] if argv is None else argv)
    try:
        matrix = load_matrix(args.repo / "rust/parity/upgrade/images.json")
        pins = load_pins(args.pins, matrix)
        if args.command == "plan":
            print(json.dumps(plan(matrix, args.size, args.expect), separators=(",", ":")))
            return 0
        if args.command == "trust":
            tags = split_tags(args.tags)
            if set(tags) - set(matrix):
                raise Refused(f"tags not in the matrix: {sorted(set(tags) - set(matrix))}")
            commits = trusted_commits(args.repo, pins, tags)
            args.write.write_text(json.dumps(commits, indent=2) + "\n", encoding="utf-8")
            pinned = [tag for tag in tags if tag in pins]
            print(f"trusted source builds: {pinned or 'none in this shard'}")
            return 0
        if args.command == "verify":
            tags = split_tags(args.tags)
            commits = trusted_commits(args.repo, pins, tags)
            problems = check_shard(args.shard_dir, tags, matrix, commits, args.repo, args.rust_sha, args.viewer_sha)
            verdict = {"tags": tags, "passed": not problems, "problems": problems}
            (args.shard_dir / "verify.json").write_text(json.dumps(verdict, indent=2) + "\n", encoding="utf-8")
            for problem in problems:
                print(f"::error::{problem}")
            print("VERIFIED" if not problems else f"NOT VERIFIED: {len(problems)} problems")
            return 0 if not problems else 1
        problems, rows = aggregate(args, matrix, pins)
        report = os.environ.get("GITHUB_STEP_SUMMARY")
        if report:
            with open(report, "a", encoding="utf-8") as handle:
                handle.write("## Upgrade from every released image\n\n| tag | shard | verdict |\n|---|---|---|\n")
                handle.write("\n".join(rows) + "\n")
        for problem in problems:
            print(f"::error::{problem}")
        print(f"ALL {len(matrix)} TAGS VERIFIED" if not problems else f"NOT VERIFIED: {len(problems)} problems")
        return 0 if not problems else 1
    except Refused as error:
        print(f"::error::{error}")
        return 1


if __name__ == "__main__":
    sys.exit(main())
