# SPDX-License-Identifier: GPL-3.0-or-later
"""Upgrade parity from each released Python image: seed in the image, compare on the host.

For every selected release tag the driver

1. gets the release image: ``drumsergio/telegram-archive@<digest>`` pinned in
   ``images.json`` (the pull is checked against that digest), or, where the
   matrix has no image (``null``), a build of that exact tag's tree from the
   checked-out git history with the tag's own Dockerfile;
2. probes the image (interpreter, package, Alembic scripts, library versions)
   without importing application code;
3. starts a fresh PostgreSQL cluster that listens only on a private Unix socket;
4. runs ``seed.py`` inside the image, with the image's own interpreter and
   adapter, once for SQLite and once for PostgreSQL. The container has no
   network, a read-only root, no capabilities, and sees only seed.py, an empty
   fixture directory and, for PostgreSQL, the socket directory;
5. checks the seeded rows and files, then runs ``compare.py`` on the host
   against those fixtures and checks its JSON report.

Results go to ``--out``: one directory per tag (logs, probe, compare report,
result.json) and ``summary.json`` / ``summary.tsv`` for the run. Exit status:
0 when every tag passed, 1 when a comparison found differences, 2 when a tag
could not be set up or the run itself could not start.

Linux only: the PostgreSQL socket is shared with the container by a bind mount.
"""

import argparse
import hashlib
import json
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
from contextlib import closing
from datetime import UTC, datetime
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
SCHEMA = "ta-upgrade-images/1"
IMAGE_REPO = "docker.io/drumsergio/telegram-archive"
TAG = re.compile(r"v\d+\.\d+\.\d+")
DIGEST = re.compile(r"sha256:[0-9a-f]{64}")
TEMPLATE = "release_template"
PG_USER = "synthetic"
PG_PORT = 5432
SEED_INSIDE = "/opt/ta-upgrade/seed.py"
SAMPLE = b"sample archive\n"
SAMPLE_PATH = "7/orchard.txt"
EXPECTED_ROWS = {"chats": 2, "messages": 3, "media": 1, "reactions": 1, "sync_status": 2}
OPTIONAL_ROWS = {"chat_folders": 1, "chat_folder_members": 1}
RECORDED_TABLES = ("users", *EXPECTED_ROWS, *OPTIONAL_ROWS)
CLIP = 600
STATUS_CODE = {"pass": 0, "fail": 1, "error": 2}
# The release whose published image must refuse a v10 archive or leave it unchanged.
PUBLISHED_9_TAG = "v9.14.2"
SECTIONS = {
    "migrations",
    "python-vs-rust",
    "media-unchanged",
    "viewer-after-migrations",
    "rust-repeat",
    "python-opens-rust",
    "viewer-after-reopen",
}


# compare.py runs from the reference tree, so these must be the current copies.
# viewer/v10_shapes.py reads the three ta-viewer files when it is imported.
REFERENCE_FILES = tuple(
    Path(name)
    for name in (
        "rust/parity/upgrade/compare.py",
        "rust/parity/upgrade/answers.py",
        "rust/crates/ta-db/tests/parity.py",
        "rust/parity/viewer/reference.py",
        "rust/parity/viewer/v10_shapes.py",
        "rust/crates/ta-viewer/api/generate_openapi.py",
        "rust/crates/ta-viewer/api/swagger.html",
        "rust/crates/ta-viewer/src/docs.rs",
    )
)


def required_sections(tag: str) -> set[str]:
    return SECTIONS | ({"published-9-start"} if tag == PUBLISHED_9_TAG else set())


# Read from inside the image with its own interpreter. It only looks at files
# and installed distributions; it never imports the application.
PROBE = r"""
import json, os, platform, re, sys
from importlib import metadata
root = os.getcwd()
pkg = "telegram_archive" if os.path.isdir(os.path.join(root, "telegram_archive", "db")) else "src"
alembic = None
for candidate in (os.path.join(root, pkg, "alembic"), os.path.join(root, "alembic")):
    if os.path.isdir(candidate):
        alembic = candidate
        break
version = None
try:
    with open(os.path.join(root, pkg, "__init__.py"), encoding="utf-8") as handle:
        found = re.search(r"^__version__\s*=\s*[\"']([^\"']+)", handle.read(), re.M)
    version = found.group(1) if found else None
except OSError:
    pass
dists = {}
for name in ("SQLAlchemy", "alembic", "asyncpg", "aiosqlite", "psycopg2", "psycopg2-binary", "greenlet"):
    try:
        dists[name] = metadata.version(name)
    except metadata.PackageNotFoundError:
        dists[name] = None
db = os.path.join(root, pkg, "db")
print(json.dumps({
    "python": platform.python_version(),
    "executable": sys.executable,
    "cwd": root,
    "uid": os.getuid(),
    "gid": os.getgid(),
    "package": pkg,
    "package_db_readable": os.path.isdir(db) and os.access(db, os.R_OK | os.X_OK),
    "alembic_scripts": alembic,
    "alembic_env": bool(alembic) and os.path.isfile(os.path.join(alembic, "env.py")),
    "app_version": version,
    "dists": dists,
}))
"""


class SetupError(Exception):
    """The run cannot start: bad arguments, missing tools or files."""


class TagError(Exception):
    """One tag could not be prepared: image, cluster, seed or report problem."""


# ---------------------------------------------------------------------------
# Small helpers
# ---------------------------------------------------------------------------


def now() -> str:
    return datetime.now(UTC).strftime("%Y-%m-%dT%H:%M:%SZ")


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def text(data: bytes | str | None) -> str:
    if data is None:
        return ""
    return data if isinstance(data, str) else data.decode("utf-8", "replace")


def tail(data: str, size: int = CLIP) -> str:
    data = data.strip()
    return data if len(data) <= size else "..." + data[-size:]


def write_json(path: Path, value) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(path.name + ".tmp")
    tmp.write_text(json.dumps(value, indent=2, ensure_ascii=False, default=str) + "\n", encoding="utf-8")
    tmp.replace(path)


def safe_path(path: Path) -> Path:
    """Paths go into ``docker --mount`` and PostgreSQL settings: keep them plain."""
    value = str(path)
    if not re.fullmatch(r"/[A-Za-z0-9._/+-]*", value):
        raise SetupError(f"path {value!r} has characters the mounts cannot carry")
    return path


def pg_env(home: Path, bindir: Path) -> dict[str, str]:
    """No inherited libpq settings (PGHOST, PGSERVICE, PGPASSFILE...) reach the tools."""
    return {
        "PATH": os.pathsep.join((str(bindir), os.defpath)),
        "HOME": str(home),
        "TZ": "UTC",
        "LC_ALL": "C",
        "PGPASSFILE": os.devnull,
        "PGSYSCONFDIR": str(home),
    }


class Steps:
    """Runs processes for one tag, logs each one in full and keeps a summary."""

    def __init__(self, out: Path, docker: str):
        self.out = out
        self.docker = docker
        self.records: list[dict] = []

    def run(
        self,
        name: str,
        argv: list[str],
        *,
        timeout: float,
        env: dict[str, str] | None = None,
        cwd: Path | None = None,
        stdin: Path | None = None,
        container: str | None = None,
        check: bool = True,
    ) -> subprocess.CompletedProcess:
        log = self.out / f"{len(self.records) + 1:02}-{name}.log"
        record = {"step": name, "argv": argv, "cwd": str(cwd) if cwd else None, "log": log.name}
        self.records.append(record)
        started = time.monotonic()
        handle = stdin.open("rb") if stdin else subprocess.DEVNULL
        try:
            proc = subprocess.run(argv, cwd=cwd, env=env, stdin=handle, capture_output=True, timeout=timeout)
        except subprocess.TimeoutExpired as error:
            if container:
                subprocess.run([self.docker, "rm", "-f", container], capture_output=True, timeout=120)
            record.update(returncode=None, timeout=timeout, seconds=round(time.monotonic() - started, 3))
            self._log(log, argv, None, error.stdout, error.stderr)
            raise TagError(f"{name}: timed out after {timeout:g} s") from error
        except OSError as error:
            record.update(returncode=None, error=str(error))
            raise TagError(f"{name}: {error}") from error
        finally:
            if stdin:
                handle.close()
        record.update(returncode=proc.returncode, seconds=round(time.monotonic() - started, 3))
        self._log(log, argv, proc.returncode, proc.stdout, proc.stderr)
        if check and proc.returncode:
            raise TagError(f"{name}: exit {proc.returncode}: {tail(text(proc.stderr) or text(proc.stdout))}")
        return proc

    @staticmethod
    def _log(path: Path, argv, code, stdout, stderr) -> None:
        path.write_text(
            f"$ {json.dumps(argv)}\nexit: {code}\n--- stdout\n{text(stdout)}\n--- stderr\n{text(stderr)}\n",
            encoding="utf-8",
        )


# ---------------------------------------------------------------------------
# Images
# ---------------------------------------------------------------------------


def normalize_repo(name: str) -> str:
    for prefix in ("docker.io/", "index.docker.io/", "registry-1.docker.io/"):
        if name.startswith(prefix):
            name = name[len(prefix) :]
    return name


def inspect_image(steps: Steps, ref: str, timeout: float) -> dict:
    proc = steps.run("inspect", [steps.docker, "image", "inspect", "--format", "{{json .}}", ref], timeout=timeout)
    data = json.loads(text(proc.stdout))
    config = data.get("Config") or {}
    labels = config.get("Labels") or {}
    return {
        "id": data["Id"],
        "repo_digests": data.get("RepoDigests") or [],
        "os": data.get("Os"),
        "architecture": data.get("Architecture"),
        "created": data.get("Created"),
        "workdir": config.get("WorkingDir") or "",
        "user": config.get("User") or "",
        "entrypoint": config.get("Entrypoint"),
        "labels": {k: v for k, v in labels.items() if k.startswith("org.opencontainers.image.")},
    }


def pull_image(steps: Steps, repo: str, digest: str, timeout: float) -> dict:
    ref = f"{repo}@{digest}"
    for attempt in range(1, 4):
        proc = steps.run(f"pull-{attempt}", [steps.docker, "pull", ref], timeout=timeout, check=False)
        if proc.returncode == 0:
            break
        if attempt == 3:
            raise TagError(f"docker pull {ref}: exit {proc.returncode}: {tail(text(proc.stderr))}")
        time.sleep(15 * attempt)
    image = inspect_image(steps, ref, timeout)
    wanted = f"{normalize_repo(repo)}@{digest}"
    if wanted not in {normalize_repo(r) for r in image["repo_digests"]}:
        raise TagError(f"pulled image does not carry {wanted}: {image['repo_digests']}")
    image.update(source="registry", ref=ref, digest=digest, verified_digest=True)
    return image


def build_image(steps: Steps, repo: Path, tag: str, pin: str, work: Path, timeout: float) -> dict:
    git = ["git", "-C", str(repo)]
    found = []
    for suffix in ("", "^{commit}"):
        proc = steps.run(
            "git-tag", [*git, "rev-parse", "--verify", "--quiet", f"refs/tags/{tag}{suffix}"], timeout=60, check=False
        )
        found.append(text(proc.stdout).strip())
        if proc.returncode or not re.fullmatch(r"[0-9a-f]{40,64}", found[-1]):
            raise TagError(f"tag {tag} is not in {repo}; check out the full history with tags (fetch-depth: 0)")
    named, commit = found
    # Only a pinned revision is ever built: the tag's Dockerfile and RUN steps execute here.
    if pin not in (named, commit):
        raise TagError(f"refs/tags/{tag} is {named} (commit {commit}), not the pinned {pin}")
    steps.run("git-dockerfile", [*git, "cat-file", "-e", f"{commit}:Dockerfile"], timeout=60)
    context = work / "source.tar"
    steps.run("git-archive", [*git, "archive", "--format=tar", "-o", str(context), commit], timeout=300)
    name = f"ta-upgrade-src:{tag}-{commit[:12]}"
    steps.run(
        "build",
        [
            steps.docker,
            "build",
            "--pull",
            "--label",
            f"org.opencontainers.image.revision={commit}",
            "--label",
            f"org.opencontainers.image.version={tag.removeprefix('v')}",
            "--label",
            "ta-upgrade-images=1",
            "--tag",
            name,
            "--file",
            "Dockerfile",
            "-",
        ],
        timeout=timeout,
        stdin=context,
        env={**os.environ, "DOCKER_BUILDKIT": "1", "BUILDKIT_PROGRESS": "plain"},
    )
    image = inspect_image(steps, name, timeout)
    image.update(source="git", ref=name, commit=commit, context_sha256=sha256(context))
    context.unlink()
    return image


def container(docker: str, name: str, image: dict, uid_gid: str, mounts: list[tuple[Path, str, bool]]) -> list[str]:
    """``docker run`` for application code: no network, read-only root, no capabilities."""
    argv = [
        docker,
        "run",
        "--rm",
        "--name",
        name,
        "--pull",
        "never",
        "--network",
        "none",
        "--user",
        uid_gid,
        "--read-only",
        "--tmpfs",
        "/tmp:rw,nosuid,nodev,size=64m",
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "--pids-limit",
        "512",
        "--label",
        "ta-upgrade-images=1",
        "--entrypoint",
        "python",
        "--workdir",
        image["workdir"] or "/app",
    ]
    for source, target, writable in mounts:
        argv += ["--mount", f"type=bind,source={source},target={target}" + ("" if writable else ",readonly")]
    return argv + [image["id"]]


# ---------------------------------------------------------------------------
# The fixture cluster
# ---------------------------------------------------------------------------


class Cluster:
    """A disposable cluster: trust auth for one role, no TCP listener, socket in a private directory."""

    def __init__(self, steps: Steps, bindir: Path, base: Path, timeout: float):
        self.steps = steps
        self.bindir = bindir
        self.base = base
        self.socket = base / "s"
        self.data = base / "d"
        self.timeout = timeout
        self.env = pg_env(base, bindir)
        self.started = False

    def tool(self, name: str) -> str:
        return str(self.bindir / name)

    def start(self) -> dict:
        self.socket.mkdir(mode=0o700)
        self.steps.run(
            "initdb",
            [self.tool("initdb"), "-D", str(self.data), "-U", PG_USER, "-A", "trust", "--no-locale", "-E", "UTF8"],
            timeout=self.timeout,
            env=self.env,
        )
        with (self.data / "postgresql.conf").open("a", encoding="utf-8") as conf:
            conf.write(
                f"\nlisten_addresses = ''\nport = {PG_PORT}\n"
                f"unix_socket_directories = '{self.socket}'\nunix_socket_permissions = 0700\n"
            )
        self.steps.run(
            "pg-start",
            [
                self.tool("pg_ctl"),
                "-D",
                str(self.data),
                "-l",
                str(self.base / "server.log"),
                "-w",
                "-t",
                "120",
                "start",
            ],
            timeout=self.timeout,
            env=self.env,
        )
        self.started = True
        if not (self.socket / f".s.PGSQL.{PG_PORT}").is_socket():
            raise TagError("the fixture cluster started without its private socket")
        listen = self.sql("pg-listen", "SHOW listen_addresses")
        if listen != "":
            raise TagError(f"the fixture cluster listens on {listen!r}; expected no TCP listener")
        server = self.sql("pg-version", "SHOW server_version")
        self.sql("pg-template", f'CREATE DATABASE "{TEMPLATE}"')
        return {"server_version": server, "listen_addresses": listen, "socket": str(self.socket)}

    def sql(self, name: str, query: str, dbname: str = "postgres") -> str:
        argv = [
            self.tool("psql"),
            "-X",
            "-q",
            "-A",
            "-t",
            "-v",
            "ON_ERROR_STOP=1",
            "-h",
            str(self.socket),
            "-p",
            str(PG_PORT),
            "-U",
            PG_USER,
            "-d",
            dbname,
            "-c",
            query,
        ]
        return text(self.steps.run(name, argv, timeout=self.timeout, env=self.env).stdout).strip()

    def dump(self, destination: Path) -> None:
        argv = [self.tool("pg_dump"), "-h", str(self.socket), "-p", str(PG_PORT), "-U", PG_USER]
        argv += ["--no-owner", "-f", str(destination), TEMPLATE]
        self.steps.run("pg-dump", argv, timeout=self.timeout, env=self.env, check=False)

    def stop(self) -> None:
        # Also after a start that timed out: the postmaster may be up without -w seeing it.
        if (self.data / "postmaster.pid").exists():
            self.steps.run(
                "pg-stop",
                [self.tool("pg_ctl"), "-D", str(self.data), "-m", "fast", "-w", "-t", "120", "stop"],
                timeout=self.timeout,
                env=self.env,
            )
        self.started = False
        shutil.rmtree(self.base, ignore_errors=True)


# ---------------------------------------------------------------------------
# Seed checks
# ---------------------------------------------------------------------------


def media_manifest(media: Path) -> dict[str, list]:
    entries = {}
    for path in sorted(media.rglob("*")):
        name = path.relative_to(media).as_posix()
        mode = oct(path.lstat().st_mode & 0o7777)
        if path.is_symlink():
            entries[name] = ["symlink", os.readlink(path)]
        elif path.is_dir():
            entries[name] = ["dir", mode]
        else:
            entries[name] = ["file", mode, sha256(path)]
    return entries


def sqlite_facts(path: Path) -> dict:
    with closing(sqlite3.connect(path.resolve().as_uri() + "?mode=ro", uri=True)) as db:
        tables = sorted(r[0] for r in db.execute("SELECT name FROM sqlite_master WHERE type = 'table'"))
        facts = {"tables": tables, "rows": {}}
        for table in RECORDED_TABLES:
            if table in tables:
                facts["rows"][table] = db.execute(f'SELECT count(*) FROM "{table}"').fetchone()[0]
        facts["alembic_version"] = (
            sorted(r[0] for r in db.execute("SELECT version_num FROM alembic_version"))
            if "alembic_version" in tables
            else None
        )
    return facts


def postgres_facts(cluster: Cluster) -> dict:
    listing = cluster.sql(
        "pg-tables",
        "SELECT coalesce(string_agg(table_name, ',' ORDER BY table_name), '') FROM information_schema.tables "
        "WHERE table_schema = 'public' AND table_type = 'BASE TABLE'",
        TEMPLATE,
    )
    tables = [t for t in listing.split(",") if t]
    facts = {"tables": tables, "rows": {}}
    for table in RECORDED_TABLES:
        if table in tables:
            facts["rows"][table] = int(cluster.sql(f"pg-count-{table}", f'SELECT count(*) FROM "{table}"', TEMPLATE))
    facts["alembic_version"] = (
        sorted(v for v in cluster.sql("pg-alembic", "SELECT version_num FROM alembic_version", TEMPLATE).split())
        if "alembic_version" in tables
        else None
    )
    return facts


def check_seed(facts: dict, orm: bool, backend: str) -> list[str]:
    problems = []
    for table, count in EXPECTED_ROWS.items():
        if facts["rows"].get(table) != count:
            problems.append(f"{backend}: {table} has {facts['rows'].get(table)} rows, expected {count}")
    for table, count in OPTIONAL_ROWS.items():
        if table in facts["tables"] and facts["rows"].get(table) != count:
            problems.append(f"{backend}: {table} has {facts['rows'].get(table)} rows, expected {count}")
    if orm and facts["alembic_version"] is not None:
        problems.append(f"{backend}: create_all seed has alembic_version {facts['alembic_version']}")
    if not orm and not facts["alembic_version"]:
        problems.append(f"{backend}: Alembic seed left no alembic_version row")
    return problems


# ---------------------------------------------------------------------------
# One tag
# ---------------------------------------------------------------------------


def check_report(report: dict, rust_sha: str, tag: str = "") -> list[str]:
    """The comparison passes only on a complete, passing report for this exact Rust binary."""
    problems = []
    if report.get("passed") is not True:
        problems.append("report.passed is not true")
    if "error" in report:
        problems.append(f"report error: {tail(str(report['error']))}")
    if (report.get("rust") or {}).get("sha256") != rust_sha:
        problems.append("report names a different Rust binary")
    backends = report.get("backends") or {}
    if sorted(backends) != ["postgres", "sqlite"]:
        problems.append(f"report covers {sorted(backends)}, expected postgres and sqlite")
    for backend, outcome in backends.items():
        sections = outcome.get("sections") or {}
        required = required_sections(tag)
        if required - sections.keys():
            problems.append(f"{backend}: missing {sorted(required - sections.keys())}")
        if outcome.get("failed") is not False or not sections:
            problems.append(f"{backend}: failed or empty")
        for name, part in sections.items():
            if part.get("passed") is not True or part.get("findings"):
                problems.append(f"{backend} {name}: {len(part.get('findings') or [])} findings")
    return problems


def section_summary(report: dict) -> dict:
    return {
        backend: {name: part.get("passed") for name, part in (outcome.get("sections") or {}).items()}
        for backend, outcome in (report.get("backends") or {}).items()
    }


def exercise(tag: str, digest: str | None, args, context: dict) -> dict:
    out = args.out / tag
    out.mkdir(parents=True)
    work = args.work / tag
    work.mkdir(parents=True)
    steps = Steps(out, args.docker)
    result: dict = {
        "tag": tag,
        "matrix_digest": digest,
        "started": now(),
        "status": "error",
        "problems": [],
        "notes": [],
    }
    cluster = None
    image = None
    try:
        # 1. The release image.
        if digest:
            image = pull_image(steps, args.image_repo, digest, args.build_timeout)
        else:
            image = build_image(steps, args.repo, tag, args.source_commits[tag], work, args.build_timeout)
        result["image"] = image
        if image["architecture"] != context["docker"]["arch"]:
            result["notes"].append(f"image is {image['architecture']}, daemon is {context['docker']['arch']}")

        # 2. What is inside it.
        uid_gid = f"{os.getuid()}:{os.getgid()}"
        probe_name = f"ta-upgrade-{os.getpid()}-{tag}-probe"
        proc = steps.run(
            "probe",
            [*container(args.docker, probe_name, image, uid_gid, []), "-c", PROBE],
            timeout=args.timeout,
            container=probe_name,
        )
        probe = json.loads(text(proc.stdout).strip().splitlines()[-1])
        result["probe"] = probe
        write_json(out / "probe.json", probe)
        if probe["app_version"] != tag.removeprefix("v"):
            # Releases up to 6.x left __version__ at 2.2.7; the image digest is the identity.
            result["notes"].append(f"package __version__ is {probe['app_version']}")
        if not probe["package_db_readable"]:
            raise TagError(f"{probe['package']}/db is missing or unreadable for uid {uid_gid} in {probe['cwd']}")
        if tag.startswith("v5."):
            orm, why = True, "5.x: the release builds its schema with create_all at startup"
        elif probe["alembic_scripts"] is None:
            orm, why = True, "the image ships no Alembic scripts; its startup create_all builds the schema"
        else:
            orm, why = False, f"alembic upgrade head with the image's {probe['alembic_scripts']}"
        result["seed_mode"] = {"orm": orm, "reason": why}

        # 3. A fresh socket-only cluster for this tag.
        cluster = Cluster(steps, args.pg_bindir, safe_path(work / "pg"), args.timeout)
        cluster.base.mkdir(mode=0o700)
        result["cluster"] = cluster.start()

        # 4. Seed both backends inside the image.
        fixture = safe_path(work / "fixture")
        fixture.mkdir()
        result["seed"] = {}
        for backend in ("sqlite", "postgres"):
            destination = fixture / backend
            options = []
            mounts = [(args.seed, SEED_INSIDE, False), (fixture, str(fixture), True)]
            if backend == "postgres":
                options += ["--socket", str(cluster.socket)]
                mounts.append((cluster.socket, str(cluster.socket), True))
            if orm:
                options.append("--orm")
            if tag == "v6.2.0" and backend == "postgres":
                options.append("--commit-legacy-lock")
            name = f"ta-upgrade-{os.getpid()}-{tag}-{backend}"
            argv = [*container(args.docker, name, image, uid_gid, mounts), SEED_INSIDE, str(destination), *options]
            steps.run(f"seed-{backend}", argv, timeout=args.timeout, container=name)
            result["seed"][backend] = {"options": options}

        # 5. What the seed left behind.
        sqlite_file = fixture / "sqlite" / "telegram_backup.db"
        if not sqlite_file.is_file():
            found = sorted(str(p.relative_to(fixture)) for p in fixture.rglob("*.db"))
            raise TagError(f"the SQLite seed wrote no {sqlite_file.relative_to(fixture)}; found {found}")
        manifests = {b: media_manifest(fixture / b / "media") for b in ("sqlite", "postgres")}
        for backend, files in manifests.items():
            sample = fixture / backend / "media" / SAMPLE_PATH
            if SAMPLE_PATH not in files or not sample.is_file() or sample.read_bytes() != SAMPLE:
                result["problems"].append(f"{backend}: media/{SAMPLE_PATH} missing or changed")
        if manifests["sqlite"] != manifests["postgres"]:
            result["problems"].append("the two seeds wrote different media trees")
        facts = {"sqlite": sqlite_facts(sqlite_file), "postgres": postgres_facts(cluster)}
        for backend, found in facts.items():
            result["seed"][backend].update(found)
            result["problems"] += check_seed(found, orm, backend)
        result["seed"]["media"] = manifests["sqlite"]
        if result["problems"]:
            raise TagError("seed check failed")

        # 6. Python against Rust on copies of both fixtures.
        before = sha256(sqlite_file)
        result["seed"]["sqlite"]["sha256"] = before
        report_path = out / "compare.json"
        argv = [
            str(args.python),
            "-m",
            "rust.parity.upgrade.compare",
            "--rust",
            str(args.rust),
            "--viewer",
            str(args.viewer),
            "--viewer-fixture",
            "seed",
            "--backend",
            "both",
            "--sqlite",
            str(sqlite_file),
            "--media",
            str(fixture / "sqlite" / "media"),
            "--pg-socket",
            str(cluster.socket),
            "--pg-template",
            TEMPLATE,
            "--workdir",
            str(work / "compare"),
            "--report",
            str(report_path),
            "--timeout",
            str(args.timeout),
        ]
        if args.expect_version:
            argv += ["--expect-version", args.expect_version]
        if tag == PUBLISHED_9_TAG:
            # This tag's image is the published 9.14.2 image: start it on a v10 archive too.
            argv += ["--published-9", image["id"], "--docker", args.docker, "--docker-home", str(Path.home())]
            argv += ["--published-9-seconds", str(args.published_9_seconds)]
            if args.published_9_command:
                argv += ["--published-9-command", args.published_9_command]
        env = {
            "PATH": os.environ.get("PATH", os.defpath),
            "HOME": str(work),
            "TZ": "UTC",
            "LC_ALL": "C.UTF-8",
            "PYTHONDONTWRITEBYTECODE": "1",
            "PYTHON_DOTENV_DISABLED": "1",
        }
        proc = steps.run("compare", argv, timeout=args.compare_timeout, env=env, cwd=args.reference, check=False)
        result["compare"] = {
            "returncode": proc.returncode,
            "verdict": (text(proc.stdout).strip().splitlines() or [""])[-1],
        }
        if not report_path.is_file():
            raise TagError(f"compare wrote no report (exit {proc.returncode}): {tail(text(proc.stderr))}")
        report = json.loads(report_path.read_text(encoding="utf-8"))
        result["compare"].update(
            report_sha256=sha256(report_path),
            telegram_archive=report.get("telegram_archive"),
            sections=section_summary(report),
            error=report.get("error"),
        )
        if sha256(sqlite_file) != before:
            result["problems"].append("compare modified the SQLite fixture")
        problems = check_report(report, context["rust"]["sha256"], tag)
        if report.get("viewer_sha256") != context["viewer"]["sha256"]:
            problems.append("comparison ran a different viewer")
        if report.get("sqlite_source_sha256") != before:
            problems.append("comparison read a different SQLite fixture")
        if report.get("workdir") != str((work / "compare").resolve()):
            problems.append("comparison used the wrong release directory")
        if proc.returncode != 0:
            problems.insert(0, f"compare exit {proc.returncode}")
        result["problems"] += problems
        if proc.returncode == 2 or "error" in report:
            result["status"] = "error"
        else:
            result["status"] = "fail" if result["problems"] else "pass"
    except TagError as error:
        result["error"] = str(error)
    except Exception as error:  # keep the evidence of every other tag
        result["error"] = f"{type(error).__name__}: {error}"
    finally:
        # Cleanup never turns a verdict into a pass; a failed stop turns a pass into an error.
        if result["status"] != "pass" or args.keep:
            try:
                if (work / "fixture").is_dir():
                    shutil.copytree(work / "fixture", out / "fixture", symlinks=True)
                if (work / "compare").is_dir():
                    shutil.copytree(work / "compare", out / "compare-work", symlinks=True)
                if cluster is not None and cluster.started:
                    cluster.dump(out / f"{TEMPLATE}.sql")
            except (OSError, TagError) as error:
                result["notes"].append(f"keeping evidence: {error}")
        if cluster is not None:
            try:
                cluster.stop()
            except (OSError, TagError) as error:
                result["problems"].append(f"cluster stop: {error}")
                result["status"] = "error"
        if image is not None and not args.keep_images:
            try:
                steps.run("image-rm", [args.docker, "image", "rm", image["ref"]], timeout=300, check=False)
            except TagError as error:
                result["notes"].append(f"image removal: {error}")
        shutil.rmtree(work, ignore_errors=True)
        result["finished"] = now()
        result["steps"] = steps.records
        write_json(out / "result.json", result)
    return result


# ---------------------------------------------------------------------------
# Run
# ---------------------------------------------------------------------------


def load_matrix(path: Path) -> dict[str, str | None]:
    try:
        matrix = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        raise SetupError(f"cannot read the image matrix {path}: {error}") from error
    if not isinstance(matrix, dict) or not matrix:
        raise SetupError(f"{path} must be a non-empty JSON object")
    for tag, digest in matrix.items():
        if not TAG.fullmatch(tag) or not (digest is None or (isinstance(digest, str) and DIGEST.fullmatch(digest))):
            raise SetupError(f"{path}: bad entry {tag!r}: {digest!r}")
    return matrix


def find_pg_bindir(given: Path | None) -> Path:
    if given:
        bindir = given
    elif shutil.which("pg_config"):
        out = subprocess.run(["pg_config", "--bindir"], capture_output=True, text=True, timeout=60)
        bindir = Path(out.stdout.strip())
    elif shutil.which("initdb"):
        bindir = Path(shutil.which("initdb")).parent
    else:
        found = [p for p in Path("/usr/lib/postgresql").glob("*/bin") if p.parent.name.isdigit()]
        if not found:
            raise SetupError("no PostgreSQL server tools; pass --pg-bindir")
        bindir = max(found, key=lambda p: int(p.parent.name))
    for tool in ("initdb", "pg_ctl", "psql", "pg_dump"):
        if not os.access(bindir / tool, os.X_OK):
            raise SetupError(f"{bindir / tool} is not executable")
    return bindir.resolve()


def parse(argv: list[str]):
    parser = argparse.ArgumentParser(
        prog="python -m rust.parity.upgrade.images",
        description="Seed old archives inside each released Python image, then compare Python and Rust upgrades.",
    )
    parser.add_argument("tags", nargs="*", help="release tags, space or comma separated (e.g. v7.0.0 v8.0.0,v9.0.0)")
    parser.add_argument("--all", action="store_true", help="every tag in the matrix")
    parser.add_argument("--viewer", type=Path, required=True, help="Viewer with parity-clock")
    parser.add_argument("--rust", type=Path, required=True, help="Rust telegram-archive executable")
    parser.add_argument("--out", type=Path, required=True, help="empty or missing directory for reports and logs")
    parser.add_argument("--matrix", type=Path, default=HERE / "images.json", help="tag -> image digest or null")
    parser.add_argument("--image-repo", default=IMAGE_REPO)
    parser.add_argument("--repo", type=Path, default=ROOT, help="checkout with full tag history and the comparison")
    parser.add_argument(
        "--reference", type=Path, help="Python 9.14.2 tree with this checkout’s rust/parity directory (default: --repo)"
    )
    parser.add_argument("--python", type=Path, default=Path(sys.executable), help="interpreter that runs compare.py")
    parser.add_argument("--pg-bindir", type=Path, help="PostgreSQL server tools (default: pg_config --bindir)")
    parser.add_argument("--docker", default="docker")
    parser.add_argument(
        "--source-commit",
        action="append",
        default=[],
        metavar="TAG=SHA",
        help="the only revision a null tag may be built from (tag object or commit); required per null tag",
    )
    parser.add_argument("--expect-version", help="passed to compare.py (its default otherwise)")
    parser.add_argument("--timeout", type=float, default=600.0, help="seconds per seed, probe or cluster step")
    parser.add_argument("--compare-timeout", type=float, default=3600.0, help="seconds for one compare.py run")
    parser.add_argument("--build-timeout", type=float, default=1800.0, help="seconds per pull or source build")
    parser.add_argument("--keep", action="store_true", help="copy fixtures and compare copies into --out on pass too")
    parser.add_argument("--keep-images", action="store_true", help="leave pulled and built images in Docker")
    parser.add_argument(
        "--published-9-seconds", type=float, default=120.0, help="how long the 9.14.2 image may run on a v10 archive"
    )
    parser.add_argument(
        "--published-9-command",
        default="",
        help="red controls only: replace the 9.14.2 image's command when it starts on a v10 archive",
    )
    args = parser.parse_args(argv)

    if args.all == bool(args.tags):
        parser.error("name tags or pass --all, not both")
    matrix = load_matrix(args.matrix.resolve())
    selected: list[str] = []
    for item in matrix if args.all else (t for arg in args.tags for t in arg.split(",")):
        item = item.strip()
        if item and item not in selected:
            selected.append(item)
    unknown = [t for t in selected if t not in matrix]
    if unknown or not selected:
        parser.error(f"tags not in {args.matrix}: {unknown or 'none given'}")
    args.selected = [(tag, matrix[tag]) for tag in selected]
    args.source_commits = {}
    for item in args.source_commit:
        tag, _, sha = item.partition("=")
        if not TAG.fullmatch(tag) or not re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}", sha):
            parser.error(f"--source-commit {item!r} must be TAG=SHA")
        args.source_commits[tag] = sha
    unpinned = [tag for tag, digest in args.selected if digest is None and tag not in args.source_commits]
    if unpinned:
        parser.error(f"no --source-commit for the source builds {unpinned}")
    args.matrix = args.matrix.resolve()

    args.viewer = args.viewer.resolve()
    if not args.viewer.is_file() or not os.access(args.viewer, os.X_OK):
        parser.error("--viewer must be an executable file")
    args.rust = args.rust.resolve()
    if not args.rust.is_file() or not os.access(args.rust, os.X_OK):
        parser.error("--rust must be an executable file")
    args.repo = args.repo.resolve()
    args.reference = (args.reference or args.repo).resolve()
    if not (args.reference / "telegram_archive/alembic.ini").is_file():
        parser.error("reference tree must contain telegram_archive/alembic.ini")
    for relative in REFERENCE_FILES:
        path = args.reference / relative
        if not path.is_file() or sha256(path) != sha256(args.repo / relative):
            parser.error(f"reference tree needs the current {relative}")
    args.seed = args.repo / "rust/parity/upgrade/seed.py"
    for needed in (args.seed, args.repo / "rust/parity/upgrade/compare.py"):
        if not needed.is_file():
            parser.error(f"--repo has no {needed.relative_to(args.repo)}")
    if not args.python.is_file() or not os.access(args.python, os.X_OK):
        parser.error("--python must be an executable file")
    args.out = args.out.resolve()
    if args.out.exists() and any(args.out.iterdir()):
        parser.error("--out must be empty or missing")
    if min(args.timeout, args.compare_timeout, args.build_timeout, args.published_9_seconds) <= 0:
        parser.error("timeouts must be positive")
    try:
        safe_path(args.seed)
    except SetupError as error:
        parser.error(str(error))
    return args


def describe_docker(docker: str) -> dict:
    proc = subprocess.run(
        [docker, "version", "--format", "{{json .Server}}"], capture_output=True, text=True, timeout=120
    )
    if proc.returncode:
        raise SetupError(f"docker is not usable: {tail(proc.stderr)}")
    server = json.loads(proc.stdout)
    return {"version": server.get("Version"), "os": server.get("Os"), "arch": server.get("Arch")}


def git_head(repo: Path) -> str | None:
    proc = subprocess.run(["git", "-C", str(repo), "rev-parse", "HEAD"], capture_output=True, text=True, timeout=60)
    return proc.stdout.strip() if proc.returncode == 0 else None


def summary_tsv(results: list[dict]) -> str:
    lines = ["tag\tstatus\timage\tseed\tcompare\tdetail"]
    for r in results:
        image = r.get("image") or {}
        source = image.get("digest") or (f"git:{image['commit']}" if image.get("commit") else "-")
        seed = "orm" if (r.get("seed_mode") or {}).get("orm") else ("alembic" if r.get("seed_mode") else "-")
        compare = (r.get("compare") or {}).get("verdict") or "-"
        detail = r.get("error") or "; ".join(r.get("problems") or []) or "-"
        lines.append("\t".join((r["tag"], r["status"], source, seed, compare, detail.replace("\t", " ")[:CLIP])))
    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    args = parse(sys.argv[1:] if argv is None else argv)
    try:
        if os.geteuid() == 0:
            raise SetupError("run as an ordinary user: initdb refuses root")
        if sys.platform != "linux":
            raise SetupError("Linux only: the fixture socket reaches the containers through a bind mount")
        args.pg_bindir = find_pg_bindir(args.pg_bindir)
        docker = describe_docker(args.docker)
        initdb = subprocess.run(
            [str(args.pg_bindir / "initdb"), "--version"], capture_output=True, text=True, timeout=60, check=True
        )
    except (OSError, subprocess.SubprocessError) as error:
        print(f"setup error: {error}", file=sys.stderr)
        return 2
    except SetupError as error:
        print(f"setup error: {error}", file=sys.stderr)
        return 2
    args.out.mkdir(parents=True, exist_ok=True)
    args.work = safe_path(Path(tempfile.mkdtemp(prefix="ta-images-", dir="/tmp")).resolve())
    context = {
        "schema": SCHEMA,
        "started": now(),
        "selected": [tag for tag, _ in args.selected],
        "viewer": {"path": str(args.viewer), "sha256": sha256(args.viewer)},
        "rust": {"path": str(args.rust), "sha256": sha256(args.rust)},
        "repo": {"path": str(args.repo), "head": git_head(args.repo)},
        "files": {
            "driver": sha256(Path(__file__).resolve()),
            "seed": sha256(args.seed),
            "compare": sha256(args.repo / "rust/parity/upgrade/compare.py"),
            "matrix": sha256(args.matrix),
        },
        "matrix": str(args.matrix),
        "image_repo": args.image_repo,
        "python": {"path": str(args.python)},
        "docker": docker,
        "postgres": {"bindir": str(args.pg_bindir), "initdb": initdb.stdout.strip()},
        "user": f"{os.getuid()}:{os.getgid()}",
    }
    results: list[dict] = []
    crashed = None
    try:
        for tag, digest in args.selected:
            print(f"== {tag} ({digest or 'build from git'})", flush=True)
            result = exercise(tag, digest, args, context)
            results.append(result)
            print(f"{tag} {result['status'].upper()}" + (f": {result.get('error')}" if result.get("error") else ""))
            for problem in result["problems"][:5]:
                print("  " + tail(problem, 300))
            write_json(args.out / "summary.json", {**context, "complete": False, "results": results})
    except Exception as error:  # a crash is an error (2), never Python's default exit 1 ("fail")
        crashed = f"{type(error).__name__}: {error}"
    finally:
        shutil.rmtree(args.work, ignore_errors=True)
    if crashed or not results:
        print(f"ERROR: run stopped after {len(results)} of {len(args.selected)} tags: {crashed}", file=sys.stderr)
        return 2
    status = max(STATUS_CODE[r["status"]] for r in results)
    counts = {s: sum(r["status"] == s for r in results) for s in STATUS_CODE}
    summary = {
        **context,
        "finished": now(),
        "complete": len(results) == len(args.selected),
        "counts": counts,
        "passed": status == 0 and len(results) == len(args.selected),
        "results": results,
    }
    write_json(args.out / "summary.json", summary)
    (args.out / "summary.tsv").write_text(summary_tsv(results), encoding="utf-8")
    print(f"{counts['pass']} pass, {counts['fail']} fail, {counts['error']} error")
    print("PASS" if summary["passed"] else ("FAIL" if status == 1 else "ERROR"))
    return status


if __name__ == "__main__":
    sys.exit(main())
