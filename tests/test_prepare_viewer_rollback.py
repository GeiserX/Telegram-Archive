"""scripts/prepare_viewer_rollback.py on real SQLite and PostgreSQL engines.

The script runs inside the 9.14.2 viewer before a rollback from v10. It must
delete every viewer session, leave share links and the archive alone, refuse
any revision other than 044, create nothing, and print no value. Every fixture
here is synthetic.
"""

import base64
import hashlib
import importlib.util
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import pytest
from sqlalchemy import text

from telegram_archive.db.base import DatabaseManager

_SCRIPT = Path(__file__).resolve().parent.parent / "scripts" / "prepare_viewer_rollback.py"


def _load_script():
    spec = importlib.util.spec_from_file_location("prepare_viewer_rollback", _SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


rollback = _load_script()

# A 9.x cookie (token_urlsafe(32), 43 characters) and the tagged digest a
# v10 viewer stores instead. Both are made up.
V9_TOKEN = "synthetic-9x-session-token".ljust(43, "a")
V10_ROW = "sha256:" + base64.urlsafe_b64encode(hashlib.sha256(V9_TOKEN.encode()).digest()).decode().rstrip("=")
SHARE_SESSION = "synthetic-share-session-token".ljust(43, "b")


async def _set_revisions(manager, *revisions):
    async with manager.engine.begin() as conn:
        await conn.execute(
            text("CREATE TABLE IF NOT EXISTS alembic_version (version_num VARCHAR(32) NOT NULL PRIMARY KEY)")
        )
        await conn.execute(text("DELETE FROM alembic_version"))
        for revision in revisions:
            await conn.execute(text("INSERT INTO alembic_version (version_num) VALUES (:v)"), {"v": revision})


@pytest.fixture
async def archive(real_db, real_adapter):
    """A synthetic archive at revision 044 with sessions, a share link and a chat."""
    await _set_revisions(real_db, "044")
    now = time.time()
    link = await real_adapter.create_viewer_token(
        label="synthetic link",
        token_hash="f" * 64,
        token_salt="e" * 64,
        created_by="synthetic-admin",
        allowed_chat_ids="[]",
    )
    await real_adapter.upsert_chat({"id": 900701, "type": "group", "title": "synthetic chat"}, account_id=1)
    await real_adapter.save_session(V9_TOKEN, "synthetic-admin", "master", None, now, now)
    await real_adapter.save_session(V10_ROW, "synthetic-viewer", "viewer", None, now, now)
    await real_adapter.save_session(
        SHARE_SESSION, "token:synthetic", "token", "[]", now, now, source_token_id=link["id"]
    )
    try:
        yield {"DATABASE_URL": real_db.database_url}
    finally:
        async with real_db.engine.begin() as conn:
            await conn.execute(text("DROP TABLE IF EXISTS alembic_version"))


async def _tokens(adapter):
    return sorted(row["token"] for row in await adapter.load_all_sessions())


async def test_revokes_every_session_and_keeps_share_links_and_archive(archive, real_adapter, capsys):
    links_before = await real_adapter.get_all_viewer_tokens()
    chats_before = await real_adapter.get_chat_count()

    assert await rollback.run(["--revoke-all"], archive) == 0

    assert await real_adapter.load_all_sessions() == []
    assert await real_adapter.get_all_viewer_tokens() == links_before
    assert await real_adapter.get_chat_count() == chats_before == 1
    out, err = capsys.readouterr()
    assert "revoked" in out and err == ""
    for value in (V9_TOKEN, V10_ROW, SHARE_SESSION, "synthetic-admin", archive["DATABASE_URL"]):
        assert value not in out


async def _metadata(manager) -> dict[str, str]:
    async with manager.engine.connect() as conn:
        return dict((await conn.execute(text("SELECT key, value FROM metadata"))).all())


async def test_removes_the_v10_clean_stop_record_and_no_other_metadata(archive, real_db):
    """A return to v10 after the rollback must not trust a record from before it."""
    async with real_db.engine.begin() as conn:
        await conn.execute(
            text("INSERT INTO metadata (key, value) VALUES ('viewer_clean_stop', 'digest'), ('other', 'kept')")
        )

    assert await rollback.run(["--revoke-all"], archive) == 0

    assert await _metadata(real_db) == {"other": "kept"}


async def test_post_commit_check_fails_when_the_clean_stop_record_comes_back(archive, real_db, monkeypatch, capsys):
    original_verify = rollback.verify

    async def viewer_writes_after_commit(engine, links_before):
        async with real_db.engine.begin() as conn:
            await conn.execute(text("INSERT INTO metadata (key, value) VALUES ('viewer_clean_stop', 'digest')"))
        await original_verify(engine, links_before)

    monkeypatch.setattr(rollback, "verify", viewer_writes_after_commit)

    assert await rollback.run(["--revoke-all"], archive) == 1
    assert "clean-stop record is still there" in capsys.readouterr().err


async def test_second_run_on_an_empty_table_passes(archive, real_adapter):
    assert await rollback.run(["--revoke-all"], archive) == 0
    assert await rollback.run(["--revoke-all"], archive) == 0
    assert await real_adapter.load_all_sessions() == []


@pytest.mark.parametrize("revisions", [("043",), ("045",), (), ("044", "043")])
async def test_refuses_any_revision_but_044_and_changes_nothing(archive, real_db, real_adapter, revisions, capsys):
    await _set_revisions(real_db, *revisions)
    before = await _tokens(real_adapter)

    assert await rollback.run(["--revoke-all"], archive) == 1

    assert await _tokens(real_adapter) == before == sorted([V9_TOKEN, V10_ROW, SHARE_SESSION])
    assert "Do not start the viewer" in capsys.readouterr().err


async def test_refuses_a_database_without_alembic_version(archive, real_db, real_adapter):
    async with real_db.engine.begin() as conn:
        await conn.execute(text("DROP TABLE alembic_version"))

    assert await rollback.run(["--revoke-all"], archive) == 1
    assert len(await _tokens(real_adapter)) == 3


@pytest.mark.parametrize("argv", [[], ["--revoke"], ["--revoke-all", "--yes"], ["revoke-all"]])
async def test_unknown_command_touches_nothing(archive, real_adapter, argv):
    assert await rollback.run(argv, archive) == 2
    assert len(await _tokens(real_adapter)) == 3


async def test_post_commit_check_fails_when_a_session_comes_back(archive, real_adapter, monkeypatch, capsys):
    """The failing check: a viewer still running writes a row after the commit."""
    original_verify = rollback.verify

    async def viewer_writes_after_commit(engine, links_before):
        now = time.time()
        await real_adapter.save_session(V9_TOKEN, "synthetic-admin", "master", None, now, now)
        await original_verify(engine, links_before)

    monkeypatch.setattr(rollback, "verify", viewer_writes_after_commit)

    assert await rollback.run(["--revoke-all"], archive) == 1
    err = capsys.readouterr().err
    assert "not empty after the commit" in err and V9_TOKEN not in err


async def test_post_commit_check_fails_when_a_share_link_changes(archive, real_adapter, monkeypatch):
    original_verify = rollback.verify

    async def link_changes_after_commit(engine, links_before):
        link = (await real_adapter.get_all_viewer_tokens())[0]
        await real_adapter.update_viewer_token(link["id"], is_revoked=1)
        await original_verify(engine, links_before)

    monkeypatch.setattr(rollback, "verify", link_changes_after_commit)

    assert await rollback.run(["--revoke-all"], archive) == 1


async def test_verify_alone_rejects_a_leftover_row(archive, real_adapter):
    """verify() can go red on its own, without the run around it."""
    engine = rollback._open_engine(archive["DATABASE_URL"])
    try:
        async with engine.connect() as conn:
            _, _, links = await rollback._read_state(conn)
        with pytest.raises(rollback.RollbackCheckFailed):
            await rollback.verify(engine, links)
    finally:
        await engine.dispose()


async def test_sqlite_connection_options_in_the_url_are_kept(archive, real_adapter):
    """A documented DATABASE_URL such as ``sqlite:///...?timeout=20`` still revokes."""
    url = archive["DATABASE_URL"]
    if not url.startswith("sqlite"):
        pytest.skip("SQLite URL options only")
    links_before = await real_adapter.get_all_viewer_tokens()

    for query in ("?timeout=20", "?timeout=20&check_same_thread=false"):
        assert await rollback.run(["--revoke-all"], {"DATABASE_URL": url + query}) == 0

    assert await real_adapter.load_all_sessions() == []
    assert await real_adapter.get_all_viewer_tokens() == links_before


async def test_sqlite_file_uri_opens_the_same_file(archive, real_adapter):
    url = archive["DATABASE_URL"]
    if not url.startswith("sqlite"):
        pytest.skip("SQLite URL options only")
    path = url.split(":///", 1)[1]

    assert await rollback.run(["--revoke-all"], {"DATABASE_URL": f"sqlite:///file:{path}?uri=true&timeout=5"}) == 0
    assert await real_adapter.load_all_sessions() == []


@pytest.mark.parametrize(
    "suffix",
    [
        "?unknown_option=1",
        "?timeout=20&timeout=30",
        "?uri=maybe",
        "?mode=memory",
        "?mode=memory&uri=true",
        "?vfs=unix-none&uri=true",
    ],
)
async def test_unsupported_sqlite_options_change_nothing(archive, real_adapter, suffix, capsys):
    url = archive["DATABASE_URL"]
    if not url.startswith("sqlite"):
        pytest.skip("SQLite URL options only")
    before = await _tokens(real_adapter)

    assert await rollback.run(["--revoke-all"], {"DATABASE_URL": url + suffix}) == 1

    assert await _tokens(real_adapter) == before
    assert url not in capsys.readouterr().err


@pytest.mark.parametrize(
    "database",
    [
        ":memory:",
        "file:{path}",  # without uri=true this names a different file
        "file://remote-host{path}?uri=true",
    ],
)
def test_sqlite_url_refuses_other_targets(tmp_path, database):
    target = tmp_path / "archive.db"
    target.touch()
    raw = "sqlite+aiosqlite:///" + database.format(path=target)
    from sqlalchemy.engine import make_url

    with pytest.raises(rollback.RollbackCheckFailed):
        rollback._viewer_uri(make_url(raw))


def _sessions_in(path) -> int:
    import sqlite3

    conn = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
    try:
        return conn.execute("SELECT COUNT(*) FROM viewer_sessions").fetchone()[0]
    finally:
        conn.close()


@pytest.mark.parametrize("form", ["sqlite:///{text}", "sqlite:///file:{text}?uri=true"])
async def test_a_symlink_before_dotdot_reaches_the_file_the_viewer_opens(archive, real_adapter, tmp_path, form):
    """``link/../x.db`` names the file the viewer's own SQLAlchemy opens.

    SQLAlchemy normalises a plain path as text, so it names root/x.db; on
    POSIX a ``file:`` URI goes to SQLite unchanged and the OS resolves ``..``
    after the link, so it names the real archive, while Windows collapses ``..``
    as text before it follows the link, so both forms name root/x.db. The script
    must follow the viewer in both cases.
    """
    url = archive["DATABASE_URL"]
    if not url.startswith("sqlite"):
        pytest.skip("SQLite paths only")
    real = Path(url.split(":///", 1)[1])
    # root/link points at real.parent/sub, so root/link/../<name> is real.
    (real.parent / "sub").mkdir()
    (tmp_path / "root").mkdir()
    (tmp_path / "root" / "link").symlink_to(real.parent / "sub", target_is_directory=True)
    # The other candidate: root/<name>, where text normalisation lands.
    import sqlite3

    other = tmp_path / "root" / real.name
    source, copy = sqlite3.connect(real), sqlite3.connect(other)
    source.backup(copy)
    source.close(), copy.close()
    assert _sessions_in(other) == 3
    viewer_url = form.format(text=f"{tmp_path}/root/link/../{real.name}")
    from sqlalchemy import create_engine

    viewer_engine = create_engine(viewer_url)
    with viewer_engine.connect() as conn:
        viewer_file = Path(conn.exec_driver_sql("PRAGMA database_list").fetchall()[0][2])
    viewer_engine.dispose()
    expected = real if form.endswith("uri=true") and os.name != "nt" else other
    assert viewer_file.resolve() == expected.resolve()
    untouched = other if expected == real else real
    left = _sessions_in(untouched)

    assert await rollback.run(["--revoke-all"], {"DATABASE_URL": viewer_url}) == 0

    assert _sessions_in(expected) == 0
    assert _sessions_in(untouched) == left == 3


async def test_a_different_file_at_open_time_changes_nothing(archive, real_adapter, monkeypatch):
    """Every write connection must hold the file SQLite opened for the viewer's URL."""
    url = archive["DATABASE_URL"]
    if not url.startswith("sqlite"):
        pytest.skip("SQLite paths only")
    before = await _tokens(real_adapter)
    real_open = rollback._open_viewer_file

    def other_identity(viewer_uri):
        path, (dev, ino) = real_open(viewer_uri)
        return path, (dev, ino + 1)

    monkeypatch.setattr(rollback, "_open_viewer_file", other_identity)

    assert await rollback.run(["--revoke-all"], archive) == 1
    assert await _tokens(real_adapter) == before


async def test_missing_sqlite_file_uri_is_not_created(tmp_path):
    target = tmp_path / "absent.db"

    assert await rollback.run(["--revoke-all"], {"DATABASE_URL": f"sqlite:///file:{target}?uri=true"}) == 1

    assert not target.exists()


async def test_missing_sqlite_file_with_options_is_not_created(tmp_path):
    target = tmp_path / "absent" / "telegram_backup.db"

    assert await rollback.run(["--revoke-all"], {"DATABASE_URL": f"sqlite:///{target}?timeout=20"}) == 1

    assert not target.parent.exists()


async def test_missing_sqlite_file_is_not_created(tmp_path, capsys):
    target = tmp_path / "absent" / "telegram_backup.db"

    assert await rollback.run(["--revoke-all"], {"DB_PATH": str(target)}) == 1

    assert not target.parent.exists()
    assert str(tmp_path) not in capsys.readouterr().err


_DB_ENV = (
    "DATABASE_URL",
    "DB_TYPE",
    "DATABASE_PATH",
    "DATABASE_DIR",
    "DB_PATH",
    "BACKUP_PATH",
    "POSTGRES_HOST",
    "POSTGRES_PORT",
    "POSTGRES_USER",
    "POSTGRES_PASSWORD",
    "POSTGRES_DB",
)


def _parity_cases(root: str) -> list[dict[str, str]]:
    return [
        {"BACKUP_PATH": f"{root}/backups"},
        {"DB_PATH": f"{root}/custom/archive.db"},
        {"DATABASE_DIR": f"{root}/v2dir"},
        {"DATABASE_PATH": f"{root}/v2/full.db", "DB_PATH": f"{root}/ignored.db"},
        {"DATABASE_PATH": "", "DB_PATH": f"{root}/fallback.db"},
        {"DB_TYPE": "SQLite", "BACKUP_PATH": f"{root}/b"},
        {"DATABASE_URL": f"sqlite:///{root}/url.db"},
        {"DATABASE_URL": "postgres://u:p@db:5432/archive"},
        {"DATABASE_URL": "postgresql://u:p@db/archive"},
        {"DATABASE_URL": "postgresql+asyncpg://u:p@db/archive"},
        {"DB_TYPE": "postgresql"},
        {
            "DB_TYPE": "postgres",
            "POSTGRES_HOST": "pg",
            "POSTGRES_PORT": "6543",
            "POSTGRES_USER": "test user@example.invalid/role:fixture",
            "POSTGRES_PASSWORD": "test-only-password",  # ggignore
            "POSTGRES_DB": "arch",
        },
    ]


def test_database_url_matches_the_viewer(monkeypatch, tmp_path):
    """The script opens the database the 9.14.2 viewer opens, for every setting it reads."""
    for case in _parity_cases(str(tmp_path)):
        for name in _DB_ENV:
            monkeypatch.delenv(name, raising=False)
        for name, value in case.items():
            monkeypatch.setenv(name, value)
        assert rollback.resolve_database_url(dict(os.environ)) == DatabaseManager()._build_database_url(), case


def test_url_resolution_creates_no_directory(tmp_path):
    target = tmp_path / "never" / "made"
    rollback.resolve_database_url({"BACKUP_PATH": str(target)})
    assert not target.exists()


# The startup guard of this 9.x viewer, on rows a real engine stored.
try:
    os.environ.setdefault("BACKUP_PATH", tempfile.mkdtemp(prefix="ta_test_rollback_"))
    from telegram_archive.web import main as web_main
except ImportError:  # pragma: no cover - web extras missing locally
    web_main = None


@pytest.mark.skipif(web_main is None, reason="viewer dependencies not importable")
async def test_viewer_refuses_v10_rows_until_the_script_ran(archive, real_adapter):
    # Match ta_scope::viewer_session_id. The tag is mandatory, even though
    # an untagged SHA-256 digest has the same length as a legacy cookie.
    assert len(V10_ROW) == 50
    assert web_main._SESSION_TOKEN_RE.fullmatch(V10_ROW.removeprefix("sha256:"))
    assert not web_main._SESSION_TOKEN_RE.fullmatch(V10_ROW)
    with pytest.raises(RuntimeError, match="did not write") as refused:
        web_main._refuse_foreign_session_rows(await real_adapter.load_all_sessions())
    assert "sh /path/to/v10/scripts/rollback-viewer.sh --revoke-all" in str(refused.value)
    assert "on the host" in str(refused.value)

    assert await rollback.run(["--revoke-all"], archive) == 0
    web_main._refuse_foreign_session_rows(await real_adapter.load_all_sessions())


@pytest.mark.skipif(web_main is None, reason="viewer dependencies not importable")
async def test_viewer_accepts_its_own_rows(archive, real_adapter):
    async with real_adapter.db_manager.engine.begin() as conn:
        await conn.execute(text("DELETE FROM viewer_sessions WHERE token = :t"), {"t": V10_ROW})
    web_main._refuse_foreign_session_rows(await real_adapter.load_all_sessions())


@pytest.mark.parametrize(
    ("path", "expected"),
    [
        (r"C:\x\y.db", "file:///C:/x/y.db"),
        (r"C:/x/y.db", "file:///C:/x/y.db"),
        (r"\\server\share\x.db", "file:////server/share/x.db"),
        (r"\\?\C:\x.db", "file:///C:/x.db"),
        (r"\\?\UNC\server\share\x.db", "file:////server/share/x.db"),
        (r"c:\x\y.db", "file:///c:/x/y.db"),
        (r"C:\a b\#?%\ñ.db", "file:///C:/a%20b/%23%3F%25/%C3%B1.db"),
    ],
)
def test_file_uri_normalizes_native_windows_paths(path, expected):
    import ntpath

    assert rollback._file_uri(path, path_module=ntpath, windows=True) == expected


async def test_missing_file_reports_the_generic_message(tmp_path, capsys):
    status = await rollback.run(["--revoke-all"], {"DATABASE_URL": f"sqlite:///{tmp_path / 'missing.db'}"})
    assert status == 1
    assert "does not exist" in capsys.readouterr().err


def test_sqlite_error_code_eight_is_not_a_hot_journal():
    from types import SimpleNamespace

    error = SimpleNamespace(sqlite_errorcode=8)
    assert "hot rollback journal" not in rollback._sqlite_open_error_message(error)


def test_file_uri_opens_a_real_temp_sqlite_file(tmp_path):
    import sqlite3

    target = tmp_path / "archive with spaces.db"
    conn = sqlite3.connect(target)
    conn.execute("CREATE TABLE marker (value TEXT)")
    conn.commit()
    conn.close()

    uri = rollback._file_uri(str(target))
    conn = sqlite3.connect(f"{uri}?mode=ro", uri=True)
    try:
        assert conn.execute("SELECT name FROM sqlite_master WHERE name = 'marker'").fetchone() == ("marker",)
    finally:
        conn.close()


def _make_hot_journal(tmp_path):
    import os
    import sqlite3

    database = tmp_path / "hot.db"
    conn = sqlite3.connect(database)
    conn.execute("PRAGMA journal_mode=DELETE")
    conn.execute("CREATE TABLE items (value TEXT)")
    conn.executemany("INSERT INTO items VALUES (?)", [("a" * 500,) for _ in range(5000)])
    conn.commit()
    conn.close()

    pid = os.fork()
    if pid == 0:
        conn = sqlite3.connect(database, isolation_level=None)
        conn.execute("PRAGMA cache_size=5")
        conn.execute("BEGIN")
        conn.execute("UPDATE items SET value = 'b' || value")
        os._exit(0)
    os.waitpid(pid, 0)
    journal = Path(f"{database}-journal")
    assert journal.exists()
    return database, journal


@pytest.mark.skipif(not hasattr(os, "fork"), reason="hot-journal test requires os.fork")
async def test_hot_rollback_journal_has_a_specific_recovery_message(tmp_path, capsys):
    database, journal = _make_hot_journal(tmp_path)
    database_before = database.read_bytes()
    journal_before = journal.read_bytes()

    status = await rollback.run(["--revoke-all"], {"DATABASE_URL": f"sqlite:///{database}"})

    assert status == 1
    assert (
        "a hot rollback journal is present: with the backup and viewer stopped, run one query on the database read-write with sqlite3 (for example `PRAGMA quick_check;`), then run this script again"
        in capsys.readouterr().err
    )
    assert database.read_bytes() == database_before
    assert journal.read_bytes() == journal_before


# 9.x calls load_dotenv() when telegram_archive/config.py is imported
# (telegram_archive/config.py:25 in 9.14.2 to 9.16.2). python-dotenv looks for
# .env from the directory of that file upwards, and a variable already set in
# the environment wins. The native rollback runs the script from the restored
# project folder, next to that .env.


def _native_project(tmp_path, archive, env_lines):
    """A restored 9.x checkout: telegram_archive/ and .env, plus a copy of the archive."""
    import sqlite3

    url = archive["DATABASE_URL"]
    if not url.startswith("sqlite"):
        pytest.skip("SQLite paths only")
    project = tmp_path / "project"
    (project / "telegram_archive").mkdir(parents=True)
    (project / "telegram_archive" / "__init__.py").write_text("")
    backups = tmp_path / "data" / "backups"
    backups.mkdir(parents=True)
    copy = backups / "telegram_backup.db"
    source, target = sqlite3.connect(url.split(":///", 1)[1]), sqlite3.connect(copy)
    source.backup(target)
    source.close(), target.close()
    assert _sessions_in(copy) == 3
    (project / ".env").write_text("".join(f"{line}\n" for line in env_lines(backups)))
    return project, copy


def _run_main(project, **extra):
    """Run the script as the guide does: python ../ta-rollback/<script> --revoke-all."""
    env = {name: value for name, value in os.environ.items() if name not in _DB_ENV}
    env["PYTHONPATH"] = str(project)
    env.update(extra)
    return subprocess.run(
        [sys.executable, str(_SCRIPT), "--revoke-all"],
        cwd=project,
        env=env,
        capture_output=True,
        text=True,
        check=False,
        timeout=120,
    )


async def test_main_reads_the_env_file_the_viewer_reads(archive, tmp_path):
    project, copy = _native_project(tmp_path, archive, lambda backups: [f"BACKUP_PATH={backups}"])

    result = _run_main(project)

    assert result.returncode == 0, result.stderr
    assert _sessions_in(copy) == 0


async def test_exported_settings_win_over_the_env_file(archive, tmp_path):
    project, copy = _native_project(tmp_path, archive, lambda backups: [f"BACKUP_PATH={tmp_path / 'absent'}"])

    result = _run_main(project, BACKUP_PATH=str(copy.parent))

    assert result.returncode == 0, result.stderr
    assert _sessions_in(copy) == 0
    assert not (tmp_path / "absent").exists()


def test_env_file_search_starts_where_the_viewer_starts():
    import telegram_archive.config

    assert rollback._viewer_dotenv_dir() == os.path.dirname(os.path.abspath(telegram_archive.config.__file__))


def test_env_file_search_starts_in_the_project_folder_without_a_9x_package(monkeypatch, tmp_path):
    import importlib.util

    monkeypatch.setattr(importlib.util, "find_spec", lambda name: None)
    monkeypatch.chdir(tmp_path)
    assert rollback._viewer_dotenv_dir() == os.getcwd()


def test_help_names_the_9x_release_you_ran_before():
    """The rollback target is the 9.x release run before 10.0, not only 9.14.2."""
    module_doc, url_doc = rollback.__doc__, rollback.resolve_database_url.__doc__
    assert "9.x release you ran before" in module_doc.splitlines()[0]
    assert "9.14.2 or later" in module_doc
    for doc in (module_doc, url_doc):
        assert "to 9.14.2." not in doc
        assert "restored 9.14.2" not in doc
        assert "the 9.14.2 viewer" not in doc
