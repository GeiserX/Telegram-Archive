"""Checks for operations, config, and CLI doc accuracy (#933, #964, #973, #979, #994)."""

import re
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
UPGRADING = ROOT / "docs" / "operations" / "upgrading.md"
TROUBLESHOOTING = ROOT / "docs" / "operations" / "troubleshooting.md"
CHOOSING_CHATS = ROOT / "docs" / "configuration" / "choosing-chats.md"
WEBHOOK = ROOT / "docs" / "configuration" / "event-webhook.md"
CLI = ROOT / "docs" / "reference" / "cli.md"
INTEGRITY_RS = ROOT / "rust" / "crates" / "ta-media" / "src" / "integrity.rs"
SERVICES_RS = ROOT / "rust" / "crates" / "ta-config" / "src" / "services.rs"
MIGRATE_RS = ROOT / "rust" / "crates" / "ta-db" / "src" / "migrate.rs"
DB_RS = ROOT / "rust" / "crates" / "ta-db" / "src" / "lib.rs"
STORAGE_RS = ROOT / "rust" / "crates" / "ta-cli" / "src" / "storage.rs"
MAIN_RS = ROOT / "rust" / "crates" / "ta-cli" / "src" / "main.rs"
LISTENER = ROOT / "docs" / "configuration" / "listener.md"
SCHEDULE = ROOT / "docs" / "configuration" / "schedule.md"
RECONCILE_RS = ROOT / "rust" / "crates" / "ta-reconcile" / "src" / "lib.rs"
REPORT_RS = ROOT / "rust" / "crates" / "ta-cli" / "src" / "runtime" / "report.rs"
ACCOUNT_RS = ROOT / "rust" / "crates" / "ta-telegram" / "src" / "account.rs"
HEALTH_RS = ROOT / "rust" / "crates" / "ta-viewer" / "src" / "health.rs"


def rust_strings(source: str, place: str, count: int = 1) -> list[str]:
    """The first string literals after ``place``, which must occur once in ``source``.

    A place that opens a block with ``{`` ends where that block does.
    """
    assert source.count(place) == 1, f"{place!r} occurs {source.count(place)} times"
    body = source.split(place)[1]
    if place.endswith("{"):
        depth = 1
        for end, char in enumerate(body):
            depth += {"{": 1, "}": -1}.get(char, 0)
            if not depth:
                body = body[:end]
                break
    found = re.findall(r'"([^"\\]*)"', body)[:count]
    assert len(found) == count, f"{place!r} holds {len(found)} of {count} messages"
    return found


def test_upgrading_does_not_target_9_14_2_alone():
    text = UPGRADING.read_text(encoding="utf-8")
    for bad in ("Stay on 9.14.2", "Restore the 9.14.2", "extra 9.14.2 viewers"):
        assert bad not in text, f"upgrading.md still targets 9.14.2 alone: {bad}"
    assert "drumsergio/telegram-archive:9.16.2" in text
    assert "drumsergio/telegram-archive-viewer:9.16.2" in text


def test_upgrading_step1_uses_run_no_deps():
    text = UPGRADING.read_text(encoding="utf-8")
    m = re.search(r"#### 1\. Stop 9\.x.*?\{ #record-100 \}(.*?)#### 2\.", text, re.S)
    assert m, "Missing #record-100 section"
    section = m.group(1)
    assert "docker compose run --rm --no-deps telegram-backup alembic current" in section
    assert "docker compose run --rm --no-deps telegram-backup python -m telegram_archive status --json" in section
    assert "docker compose run --rm --no-deps telegram-backup python -m telegram_archive stats" in section


def test_troubleshooting_bash_blocks_use_archive_tg_not_legacy_python():
    text = TROUBLESHOOTING.read_text(encoding="utf-8")
    blocks = re.findall(r"```bash\n(.*?)```", text, re.S)
    for block in blocks:
        assert "python -m telegram_archive" not in block, f"Legacy command in bash block:\n{block}"


def test_troubleshooting_and_choosing_chats_mark_9x_and_quote_v10():
    ts = TROUBLESHOOTING.read_text(encoding="utf-8")
    cc = CHOOSING_CHATS.read_text(encoding="utf-8")
    for doc_name, text in (("troubleshooting.md", ts), ("choosing-chats.md", cc)):
        for legacy in (
            "invalid literal for int()",
            "Could not write heartbeat",
            "unrecognised database configuration",
        ):
            for line in text.splitlines():
                if legacy in line:
                    assert "9.x" in line, f"{doc_name} quotes {legacy!r} without 9.x mark: {line}"
    assert "error: <VAR>: expected an integer." in ts
    assert "error: <VAR>: expected an integer." in cc
    # The words of the log line are in the scheduler's report.
    report = (ROOT / "rust/crates/ta-cli/src/runtime/report.rs").read_text(encoding="utf-8")
    assert 'warn!("Could not write heartbeat")' in report
    assert "the backup logs `Could not write heartbeat`" in ts


def test_troubleshooting_splits_db_type_and_database_url_errors():
    ts = TROUBLESHOOTING.read_text(encoding="utf-8")
    db_type_rows = [line for line in ts.splitlines() if line.startswith("| `error: DB_TYPE: unsupported value`")]
    assert db_type_rows, "Missing DB_TYPE troubleshooting row"
    assert "postgresql+psycopg2://" not in db_type_rows[0], (
        "DB_TYPE row must not list an unsupported DATABASE_URL scheme as a cause in 10.0"
    )

    # Each program prints its own text for the same bad URL.
    (invalid,) = rust_strings(DB_RS.read_text(encoding="utf-8"), "pub enum Error {")
    (backup,) = rust_strings(STORAGE_RS.read_text(encoding="utf-8"), "pub fn db_error(")
    (viewer,) = rust_strings(HEALTH_RS.read_text(encoding="utf-8"), "pub fn from_url(")
    (check,) = rust_strings(MAIN_RS.read_text(encoding="utf-8"), "ta_db::Database::check_config(config)")
    symptoms = [line.split(" | ")[0] for line in ts.splitlines() if "postgresql+psycopg2://" in line]
    assert symptoms == [
        f"| `{backup.replace('{e}', invalid)}` from the backup or `{viewer}` from the viewer at start"
        " (9.x: `ERROR: unrecognised database configuration`)"
    ]
    assert f"`config check` prints `error: {check.replace('{error}', invalid)}`" in ts


def _assert_index_message(up_text: str, migrate: str) -> None:
    """The guide quotes the one line that every index build prints, in full."""
    (quoted,) = set(re.findall(r"`(Building index [^`]*)`", up_text))
    # No build prints any other line.
    printed = {
        re.sub(r" on (\{table\}|media_transcripts)\.", " on <table>.", message).replace("{name}", "<name>")
        for message in re.findall(r'"(Building index [^"]*)"', migrate)
    }
    assert printed == {quoted}
    tables = ["{table}"]
    # PostgreSQL builds its one index on its own, so it has its own line.
    if "CREATE INDEX CONCURRENTLY" in migrate:
        tables.append("media_transcripts")
    for table in tables:
        line = quoted.replace("<name>", "{name}").replace("<table>", table)
        assert f'"{line}"' in migrate, f"no index build prints {line!r}"


def test_upgrading_quotes_the_whole_index_message():
    up, migrate = UPGRADING.read_text(encoding="utf-8"), MIGRATE_RS.read_text(encoding="utf-8")
    _assert_index_message(up, migrate)
    # Control: the guide differs in its ending only.
    with pytest.raises(AssertionError):
        _assert_index_message(up.replace("Do not stop it.`", "Do not stop.`"), migrate)
    # Controls: each builder's line differs in its first word, or its ending.
    if "CREATE INDEX CONCURRENTLY" not in migrate:
        migrate += '''
            "Building index {name} on media_transcripts. This can take several minutes on large archives. Do not stop it."
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS ix_media_transcripts_event_at"'''
    _assert_index_message(up, migrate)
    # Control: another build prints a line that contradicts the guide.
    extra = '"Building index {name} on {table}. This takes a few seconds. Stop it whenever you like."'
    with pytest.raises(AssertionError):
        _assert_index_message(up, migrate + extra)
    for table in ("{table}", "media_transcripts"):
        line = f"Building index {{name}} on {table}. This can take several minutes on large archives. Do not stop it."
        for changed in (line.replace("Building", "Creating"), line.replace(" Do not stop it.", "")):
            with pytest.raises(AssertionError):
                _assert_index_message(up, migrate.replace(line, changed))


# The branch of EventWebhook::validate that refuses each setting.
WEBHOOK_BRANCHES = {
    "EVENT_WEBHOOK_URL": "if !valid_url {",
    "EVENT_WEBHOOK_METHOD": 'if !matches!(self.method.as_str(), "POST" | "PUT") {',
    "EVENT_WEBHOOK_HEADERS": "serde_json::from_str(headers)",
    "EVENT_WEBHOOK_EVENTS": "if requested.is_empty()",
    "EVENT_WEBHOOK_CHAT_IDS": '.ids("EVENT_WEBHOOK_CHAT_IDS")',
}


def _assert_webhook_message(name: str, services: str, wh_text: str) -> None:
    (message,) = rust_strings(services, WEBHOOK_BRANCHES[name])
    assert message.startswith(f"{name} ")
    ending = re.search(r"logs one warning that names the variable and ends with `([^`]+)`", wh_text)
    assert ending and message.endswith(f" {ending[1]}"), message


@pytest.mark.parametrize("name", WEBHOOK_BRANCHES)
def test_webhook_warning_matches_its_branch(name):
    services, wh_text = SERVICES_RS.read_text(encoding="utf-8"), WEBHOOK.read_text(encoding="utf-8")
    _assert_webhook_message(name, services, wh_text)
    # Control: only this branch's message changes.
    start = services.index(WEBHOOK_BRANCHES[name])
    changed = services[:start] + services[start:].replace("webhook disabled", "webhook off", 1)
    with pytest.raises(AssertionError):
        _assert_webhook_message(name, changed, wh_text)


MEDIA_BRANCHES = {"Left alone:": "if r.kept > 0 {", "Placeholders:": "if r.placeholders > 0 {"}


def _assert_media_line(label: str, integrity: str, cli_text: str) -> None:
    printed, note = rust_strings(integrity, MEDIA_BRANCHES[label], 2)
    assert printed == label
    lines = [re.sub(r"\s+", " ", line).strip() for line in cli_text.splitlines()]
    assert f"{label} <n> {note.strip()}" in lines


@pytest.mark.parametrize("label", MEDIA_BRANCHES)
def test_check_media_line_matches_its_branch(label):
    integrity, cli_text = INTEGRITY_RS.read_text(encoding="utf-8"), CLI.read_text(encoding="utf-8")
    _assert_media_line(label, integrity, cli_text)
    # Control: only this branch's note changes.
    start = integrity.index(MEDIA_BRANCHES[label])
    changed = integrity[:start] + integrity[start:].replace(')",', ', changed)",', 1)
    with pytest.raises(AssertionError):
        _assert_media_line(label, changed, cli_text)
    # Control: the branch prints nothing.
    emptied = integrity[: start + len(MEDIA_BRANCHES[label])] + integrity[integrity.index("\n    }\n", start) :]
    with pytest.raises(AssertionError):
        _assert_media_line(label, emptied, cli_text)


def _check_line():
    return re.search(r'"(Message reconciliation checked [^"]*)"', RECONCILE_RS.read_text(encoding="utf-8"))[1]


def test_the_check_summary_is_the_line_of_the_code():
    shown = re.findall(r"^Message reconciliation checked .*$", SCHEDULE.read_text(encoding="utf-8"), re.M)
    assert len(shown) == 1
    pattern = r"(?:\d+|true|false)".join(re.escape(part) for part in _check_line().split("{}"))
    assert re.fullmatch(pattern, shown[0])


def test_the_table_quotes_the_causes_that_the_check_writes():
    code = "".join(path.read_text(encoding="utf-8") for path in (RECONCILE_RS, RECONCILE_RS.with_name("cycle.rs")))
    code = code.split("mod log_tests {", 1)[0] + code.split("impl<'a> Cycle<'a> {", 1)[1]
    table = SCHEDULE.read_text(encoding="utf-8").split("| Line in the log | What it means |", 1)[1].split("\n\n", 1)[0]
    causes = re.findall(r"^\| `([^`]+):`", table, re.M)
    assert len(causes) == 6
    for cause in causes:
        assert cause in code


def test_the_table_explains_only_counts_of_the_line():
    page = SCHEDULE.read_text(encoding="utf-8")
    table = page.split("| Count | Meaning |", 1)[1].split("\n\n", 1)[0]
    counts = re.findall(r"^\| `([^`]+)`", table, re.M)
    assert len(counts) == 6
    for count in counts:
        assert f"{count} {{}}" in _check_line()


@pytest.mark.parametrize(
    ("page", "line", "source"),
    [
        ("listener.md", "Starting real-time listener...", REPORT_RS),
        ("listener.md", "Real-time listener started successfully", REPORT_RS),
        ("listener.md", "Failed to start listener:", REPORT_RS),
        ("listener.md", "Cannot start listener:", REPORT_RS),
        ("listener.md", "with its update state", ACCOUNT_RS),
        ("listener.md", "without saved update state", ACCOUNT_RS),
        ("schedule.md", "Error checking for deleted and edited messages:", RECONCILE_RS),
    ],
)
def test_each_quoted_line_is_in_the_code(page, line, source):
    assert line in (ROOT / "docs" / "configuration" / page).read_text(encoding="utf-8")
    assert line in source.read_text(encoding="utf-8")


@pytest.mark.parametrize("line", ["Catch-up: resuming", "No saved update state", "Older-message rotation: re-checked"])
def test_the_pages_quote_no_line_that_only_9x_wrote(line):
    assert line not in LISTENER.read_text(encoding="utf-8") + SCHEDULE.read_text(encoding="utf-8")


def test_no_command_page_promises_a_python_traceback():
    assert "traceback" not in CLI.read_text(encoding="utf-8").lower()
