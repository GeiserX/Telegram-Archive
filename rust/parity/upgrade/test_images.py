# SPDX-License-Identifier: GPL-3.0-or-later
"""Offline controls for the historical rollback baseline and its verdict."""

import json
import shutil
import sys

import pytest

from rust.ci.upgrade_images import BACKENDS, PUBLISHED_9_SECTION, SECTIONS, check_report
from rust.parity.upgrade import images


def test_reference_must_use_the_current_comparison(tmp_path):
    oracle = tmp_path / "oracle"
    archive = oracle / "telegram_archive"
    archive.mkdir(parents=True)
    (archive / "alembic.ini").touch()
    dest = oracle / "rust/parity"
    shutil.copytree(images.ROOT / "rust/parity", dest)
    for relative in images.REFERENCE_FILES:
        if not (oracle / relative).exists():
            (oracle / relative).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(images.ROOT / relative, oracle / relative)
    args = [
        "v9.14.2",
        "--reference",
        str(oracle),
        "--viewer",
        sys.executable,
        "--rust",
        sys.executable,
        "--out",
        str(tmp_path / "evidence"),
    ]
    selected = images.parse(args)
    assert selected.reference == oracle.resolve()
    assert selected.repo == images.ROOT
    (dest / "viewer/v10_shapes.py").write_text("# stale response expectations\n")
    with pytest.raises(SystemExit) as error:
        images.parse(args)
    assert error.value.code == 2
    shutil.copyfile(images.ROOT / "rust/parity/viewer/v10_shapes.py", dest / "viewer/v10_shapes.py")
    images.parse(args)
    # v10_shapes.py reads ta-viewer files on import; a reference without them cannot compare.
    (oracle / "rust/crates/ta-viewer/src/docs.rs").unlink()
    with pytest.raises(SystemExit) as error:
        images.parse(args)
    assert error.value.code == 2


def test_verdict_requires_python_9142_and_both_viewer_runs():
    digest = "2" * 64
    report = {
        "passed": True,
        "telegram_archive": "9.14.2",
        "rust": {"sha256": digest},
        "backends": {
            db: {
                "failed": False,
                "sections": {name: {"passed": True, "findings": []} for name in SECTIONS},
            }
            for db in BACKENDS
        },
    }
    assert check_report(report, digest) == []
    for wrong in (None, "9.15.0", "10.0.0"):
        assert check_report({**report, "telegram_archive": wrong}, digest)
    for db in BACKENDS:
        sections = report["backends"][db]["sections"]
        for section in ("viewer-after-migrations", "viewer-after-reopen"):
            saved = sections.pop(section)
            assert check_report(report, digest)
            sections[section] = saved


@pytest.mark.parametrize("verdict", [check_report, images.check_report], ids=["ci", "driver"])
def test_9142_needs_a_clean_published_start_on_a_v10_archive(verdict):
    digest = "2" * 64
    sections = {name: {"passed": True, "findings": []} for name in SECTIONS}
    report = {
        "passed": True,
        "telegram_archive": "9.14.2",
        "rust": {"sha256": digest},
        "backends": {db: {"failed": False, "sections": dict(sections)} for db in BACKENDS},
    }
    # Older releases do not start the published 9.14.2 image; 9.14.2 must.
    assert verdict(report, digest, "v9.10.0") == []
    assert verdict(report, digest, "v9.14.2")
    for db in BACKENDS:
        report["backends"][db]["sections"]["published-9-start"] = {"passed": True, "findings": []}
    assert verdict(report, digest, "v9.14.2") == []
    # A start that changed a row is not a pass.
    changed = {"passed": False, "findings": [{"kind": "rows", "table": "messages"}]}
    report["backends"]["sqlite"]["sections"]["published-9-start"] = changed
    assert verdict(report, digest, "v9.14.2")


def test_tag_evidence_rejects_reused_reports_even_with_updated_hashes(tmp_path):
    from rust.ci.upgrade_images import check_tag, sha256

    tag = "v9.14.2"
    base = tmp_path / tag
    base.mkdir()
    binary, viewer, seed = "1" * 64, "2" * 64, "3" * 64
    digest = "sha256:" + "a" * 64
    report = {
        "passed": True,
        "telegram_archive": "9.14.2",
        "rust": {"sha256": binary},
        "viewer_sha256": viewer,
        "sqlite_source_sha256": seed,
        "workdir": f"/scratch/{tag}/compare",
        "backends": {
            db: {
                "failed": False,
                # 9.14.2 also starts the published 9.14.2 image on the v10 archive.
                "sections": {name: {"passed": True, "findings": []} for name in SECTIONS | {PUBLISHED_9_SECTION}},
            }
            for db in BACKENDS
        },
    }

    def verify(*, stale_result=False, **changes):
        image = {"source": "registry", "digest": digest, "verified_digest": True}
        path = base / "compare.json"
        path.write_text(json.dumps(report | changes))
        result = {
            "tag": tag,
            "status": "pass",
            "image": image,
            "seed": {"sqlite": {"sha256": seed}},
            "steps": [{"step": "compare", "argv": ["compare", "--viewer", "/viewer"]}],
            "compare": {"returncode": 0, "report_sha256": sha256(path)},
        }
        (base / "result.json").write_text(json.dumps(result | ({"tag": "v9.9.0"} if stale_result else {})))
        return check_tag(result, tmp_path, {tag: digest}, {}, binary, "/viewer", viewer)

    assert verify() == []
    assert verify(viewer_sha256=binary) == ["report names a different viewer binary"]
    assert verify(sqlite_source_sha256="4" * 64) == ["report does not match the seeded SQLite fixture"]
    assert verify(workdir="/scratch/v9.9.0/compare") == ["report belongs to a different release directory"]
    assert verify(stale_result=True) == ["result.json is missing or differs from the summary"]


def test_only_the_latest_attempt_counts_and_every_shard_is_required(tmp_path, monkeypatch):
    from types import SimpleNamespace

    from rust.ci import upgrade_images as verdict

    matrix = {"v9.14.1": "sha256:" + "a" * 64, "v9.14.2": "sha256:" + "b" * 64}
    plan = verdict.plan(matrix, 1, 2)
    args = SimpleNamespace(
        plan=json.dumps(plan),
        expect=2,
        size=1,
        artifacts=tmp_path,
        repo=tmp_path,
        rust_sha="1" * 64,
        viewer_sha="2" * 64,
    )

    # Individual report verification is tested above. Isolate the selection
    # of artifacts when a failed Actions job is rerun.
    def check(path, *_):
        return [] if (path / "pass").is_file() else ["failed comparison"]

    monkeypatch.setattr(verdict, "check_shard", check)
    first = tmp_path / "upgrade-shard-01-attempt-1"
    first.mkdir()
    (first / "pass").touch()
    assert verdict.aggregate(args, matrix, {})[0] == ["shard 02: no evidence artifact"]
    other = tmp_path / "upgrade-shard-02-attempt-9"
    other.mkdir()
    (other / "pass").touch()
    assert not verdict.aggregate(args, matrix, {})[0]

    current = tmp_path / "upgrade-shard-02-attempt-10"
    current.mkdir()
    errors, rows = verdict.aggregate(args, matrix, {})
    assert len(errors) == 1 and current.name in errors[0]
    assert "NOT PASSED" in rows[1] and "pass" in rows[0]
    (current / "pass").touch()
    (other / "pass").unlink()
    assert not verdict.aggregate(args, matrix, {})[0]

    plan["include"][1]["tags"] = "v9.14.1"
    args.plan = json.dumps(plan)
    with pytest.raises(verdict.Refused, match="plan differs"):
        verdict.aggregate(args, matrix, {})
