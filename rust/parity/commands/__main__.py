"""Compare the Python and Rust executables in disposable offline directories."""

import argparse
import difflib
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
from collections import Counter
from dataclasses import dataclass, replace
from pathlib import Path

from .cases import DB, Case, cases, seed

ROOT = Path(__file__).resolve().parents[3]


@dataclass(frozen=True)
class Result:
    code: int
    stdout: bytes
    stderr: bytes
    paths: tuple[str, ...]


def invoke(case: Case, root: Path, candidate: Path | None = None) -> Result:
    env = {
        "HOME": str(root),
        "TMPDIR": str(root),
        "PATH": "/usr/bin:/bin",
        "TZ": "UTC",
        "LANG": "en_US.UTF-8",
        "NO_COLOR": "1",
        "COLUMNS": "80",
        "LOG_LEVEL": "ERROR",
        "BACKUP_PATH": str(root / "backups"),
        "SESSION_DIR": str(root / "session"),
        "HEARTBEAT_FILE": str(root / "heartbeat"),
        "SCHEDULE": "0 0 * * *",
        "ENABLE_LISTENER": "true",
        **case.env,
    }
    # Native discovery stops here. The 9.x switch is Python-only and
    # deliberately elicits an ignored-setting warning from the new binary.
    (root / ".env").touch(exist_ok=False)
    if candidate:
        argv = [str(candidate), *case.args]
    else:
        env["PYTHON_DOTENV_DISABLED"] = "1"
        env["PYTHONPATH"] = str(ROOT)
        argv = [sys.executable, "-B", "-s", "-P"]
        if case.args == ("check-health",):
            argv.append(str(ROOT / "scripts/healthcheck_backup.py"))
        else:
            argv.extend(["-m", "telegram_archive", *case.args])
    if sys.platform == "darwin":
        argv = ["/usr/bin/sandbox-exec", "-p", "(version 1)(allow default)(deny network*)", *argv]
    proc = subprocess.run(argv, cwd=root, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=45)
    paths = []
    for path in root.rglob("*"):
        if path.is_symlink():
            raise RuntimeError(f"{case.name}: unexpected symlink")
        paths.append(str(path.relative_to(root)) + ("/" if path.is_dir() else ""))
    return Result(proc.returncode, proc.stdout, proc.stderr, tuple(sorted(paths)))


def compare(case: Case, reference: Result, candidate: Result) -> list[str]:
    changes = []
    if reference.code != candidate.code:
        changes.append("exit")
        print(f"  exit {reference.code} -> {candidate.code}")
    for key in ("stdout", "stderr", "paths"):
        expected, actual = getattr(reference, key), getattr(candidate, key)
        if expected == actual:
            continue
        changes.append(key)
        if key == "paths":
            print(f"  Python paths {expected!r}\n  Rust paths   {actual!r}")
            continue
        if key == "stdout" and "--json" in case.args and expected:
            # Diagnostic only. Whitespace, key order and final newlines still fail.
            try:
                same = json.dumps(json.loads(expected), sort_keys=True) == json.dumps(
                    json.loads(actual), sort_keys=True
                )
                print("  JSON values match" if same else "  JSON values differ")
            except ValueError, UnicodeError:
                print("  invalid JSON")
        before, after = (s.decode("utf-8", "backslashreplace").splitlines(keepends=True) for s in (expected, actual))
        for line in difflib.unified_diff(before, after, f"python/{key}", f"rust/{key}", n=1):
            print(line, end="" if line.endswith("\n") else "\n\\ No newline at end of file\n")
    return changes


def observe(case: Case, initial: Path, candidate: Path | None = None) -> Result:
    root = initial.parent / "run"
    shutil.copytree(initial, root)
    result = invoke(case, root, candidate)
    shutil.rmtree(root)
    return result


_REFERENCE_ROOT_HELP_SHA256 = "3758b16c87c2cb4aaa7ab2749adc6041e6fa7abc3b846e0b75a2c8d9a3ab922a"


def _load_v10_root_help() -> bytes:
    """Read the top-level help text from ta-command/src/help.rs so parity cannot drift from it."""
    rust = (ROOT / "rust/crates/ta-command/src/help.rs").read_text(encoding="utf-8")
    entry = rust.split('(false, "archive-tg") => {', 1)[1]
    body = entry.split('r#"', 1)[1].split('"#', 1)[0].encode("utf-8")
    if b"usage: archive-tg" not in body or b"archive-tg auth import-telethon" not in body:
        raise RuntimeError("cannot read the v10 top-level help from ta-command/src/help.rs")
    return body


_V10_ROOT_HELP = _load_v10_root_help()

_REFERENCE_MIGRATE_HELP_SHA256 = "af486dd358640715cf656c6a2bb6337463cc2460c4904c73b15033c9539a32f5"


def _load_v10_migrate_help() -> bytes:
    """Read the migrate help from ta-command/src/help.rs; v10 adds --status to it."""
    rust = (ROOT / "rust/crates/ta-command/src/help.rs").read_text(encoding="utf-8")
    entry = rust.split('(false, "migrate") => {', 1)[1]
    body = entry.split('r#"', 1)[1].split('"#', 1)[0].encode("utf-8")
    if b"usage: archive-tg migrate" not in body or b"--status" not in body:
        raise RuntimeError("cannot read the v10 migrate help from ta-command/src/help.rs")
    return body


_V10_MIGRATE_HELP = _load_v10_migrate_help()


def expected_native(case: Case, reference: Result) -> Result:
    """Require the approved migration notices without discarding any candidate diagnostics."""
    notices = {
        "path-new-parent": ("DATABASE_PATH",),
        "path-url": ("DATABASE_DIR", "DATABASE_PATH"),
        "path-long": ("DATABASE_DIR", "DATABASE_PATH"),
        "path-dir": ("DATABASE_DIR",),
    }
    if case.name in {"root", "help", "data-only"}:
        if hashlib.sha256(reference.stdout).hexdigest() != _REFERENCE_ROOT_HELP_SHA256:
            raise AssertionError("9.x top-level help changed")
        return replace(reference, stdout=_V10_ROOT_HELP)
    # Only the native entry point offers these global options and auth action.
    auth_usage = b"usage: archive-tg auth [-h] [--qr]"
    native_auth_usage = b"usage: archive-tg auth [-h] [--qr | import-telethon --from PATH [--account N]]"
    if reference.stderr.startswith(b"usage: archive-tg "):
        usage = reference.stderr.replace(
            b"usage: archive-tg [-h] [--data-dir PATH] <command> ...", _V10_ROOT_HELP.splitlines()[0], 1
        ).replace(auth_usage, native_auth_usage, 1)
        reference = replace(reference, stderr=usage)
    if case.name == "help-auth":
        extra = (
            b"  archive-tg auth import-telethon --from PATH [--account N]\n"
            b"      Reuse a 9.x Telethon session after stopping 9.x.\n\n"
        )
        help_text = reference.stdout.replace(auth_usage, native_auth_usage, 1)
        return replace(reference, stdout=help_text.replace(b"options:\n", extra + b"options:\n", 1))
    if case.name == "unknown":
        choices = reference.stderr.replace(b"'backfill-details')", b"'backfill-details', 'config', 'viewer')")
        return replace(reference, stderr=choices)
    if case.name == "help-migrate":
        if hashlib.sha256(reference.stdout).hexdigest() != _REFERENCE_MIGRATE_HELP_SHA256:
            raise AssertionError("9.x migrate help changed")
        return replace(reference, stdout=_V10_MIGRATE_HELP)
    if case.name == "bad-config":
        original = (
            b"Stats failed: TELEGRAM_API_ID must be the numeric API ID from https://my.telegram.org/apps "
            b"(it looks like a placeholder or typo is still in place)\n"
        )
        if reference.stderr != original:
            raise AssertionError("9.x invalid API ID diagnostic changed")
        return replace(
            reference,
            stderr=(b"Stats failed: TELEGRAM_API_ID: expected the numeric API ID from https://my.telegram.org/apps.\n"),
        )
    if "stats" in case.args and reference.code == 0:
        out = reference.stdout
        for old, new in (
            (b"Total chats:        ", b"Chats (per account): "),
            (b"Total messages:     ", b"Total messages:      "),
            (b"Media files:        ", b"Downloaded media:    "),
            (b"Total storage:      ", b"Total storage:       "),
        ):
            out = out.replace(old, new, 1)
        reference = replace(reference, stdout=out)
    if case.name.startswith("list-"):
        # The fixture orders the two accounts' shared chat by latest message,
        # then the group, then the private chat without messages.
        out = reference.stdout.replace(b"ID              Type", b"Account  ID              Type", 1)
        for start, account in [
            (b"7               private    Second", 2),
            (b"-42             group", 1),
            (b"7               private    First", 1),
        ]:
            out = out.replace(b"\n" + start, f"\n{account:<8} ".encode() + start, 1)
        reference = replace(reference, stdout=out.replace(b" chats\n", b" account-chat pairs\n", 1))
    if case.name.startswith("status-"):
        reference = replace(reference, stdout=reference.stdout.replace(b"  Media files: ", b"  Media rows:  ", 1))
    prefix = b"".join(
        f"warning: Translated {name} to DB_PATH. Update the name before v11.\n".encode()
        for name in notices.get(case.name, ())
    )
    return replace(reference, stderr=prefix + reference.stderr) if prefix else reference


def run(selected: list[Case], binary: Path, work: Path) -> int:
    counts = Counter()
    template = work / "template.db"
    initial = work / "initial"
    with binary.open("rb") as executable:
        digest = hashlib.file_digest(executable, "sha256").hexdigest()
    print(f"Candidate SHA-256 {digest}")
    for case in selected:
        if case.fixture and case.args != ("check-health",) and not template.exists():
            # Let the oracle create the full schema once. Restore the same bytes
            # for both CLIs so status.database.size_bytes remains comparable.
            base = work / "init"
            base.mkdir()
            setup = invoke(Case("init", ("stats",)), base)
            if setup.code or not (base / DB).is_file():
                raise RuntimeError(f"cannot initialize Python fixture: {setup.stderr!r}")
            (base / DB).rename(template)

        print(f"CASE {case.name} {case.args!r}", flush=True)
        initial.mkdir()
        seed(case, initial, template)
        reference = observe(case, initial)
        if reference.code != case.code:
            raise RuntimeError(f"{case.name}: expected Python exit {case.code}, got {reference!r}")
        changes = compare(case, expected_native(case, reference), observe(case, initial, binary))
        shutil.rmtree(initial)
        if changes:
            print(f"DIFF {case.name} {' '.join(changes)}")
            counts.update(["cases", *changes])
    with binary.open("rb") as executable:
        if hashlib.file_digest(executable, "sha256").hexdigest() != digest:
            raise RuntimeError("candidate changed during comparison, rerun on a stable binary")
    print(
        f"{len(selected)} cases, {counts['cases']} different, {counts['exit']} exit, "
        f"{counts['stdout']} stdout, {counts['stderr']} stderr, {counts['paths']} paths"
    )
    return int(bool(counts))


def main():
    suite = {case.name: case for case in cases()}
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", required=True, type=Path, help="Trusted local telegram-archive executable")
    parser.add_argument("--case", action="append", choices=suite, help="Run one case (repeatable)")
    args = parser.parse_args()
    binary = args.candidate.resolve(strict=True)
    if not binary.is_file() or not os.access(binary, os.X_OK):
        parser.error("candidate must be an executable file")
    selected = [suite[name] for name in args.case] if args.case else list(suite.values())
    with tempfile.TemporaryDirectory(prefix="commands-", dir=Path.cwd()) as work:
        return run(selected, binary, Path(work))


if __name__ == "__main__":
    sys.exit(main())
