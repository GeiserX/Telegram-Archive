"""Guard extraction, synthesis, redaction and comparison; plant mismatches that must not pass.

Unit tests need neither loader. The end-to-end tests run only when
``TA_CONFIG_PROBE`` names a built ``config_probe`` and the checkout has
``telegram_archive``.
"""

import io
import json
import os
import re
import stat
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

try:
    from . import configs as m
except ImportError:
    import configs as m

HERE = Path(__file__).resolve()
PROBE_SOURCE = HERE.parents[2] / "crates/ta-config/examples/config_probe.rs"

PY_CONFIG = """
_TG_ACCOUNT_CREDENTIAL_SUFFIXES = ("API_ID", "API_HASH", "PHONE_NUMBER", "LABEL", "SESSION_NAME")
_TG_ACCOUNT_FILTER_SUFFIXES = (
    "CHAT_IDS",
    "CHAT_TYPES",
)
x = _parse_bool_env("DOWNLOAD_MEDIA", True)
y = _parse_int_env("BATCH_SIZE", 100)
z = _parse_float_env("DATABASE_TIMEOUT", 60.0)
w = self._parse_id_list(
    os.getenv("GLOBAL_INCLUDE_CHAT_IDS") or os.getenv("INCLUDE_CHAT_IDS", "")
)
s = os.getenv("SCHEDULE") or "0 3 * * *"
t = os.environ.get("CHAT_TYPES")
"""

RS_CONFIG = """
let a = env.flag("DOWNLOAD_MEDIA", true)?;
let b = env.raw("SCHEDULE");
let c = ["DATABASE_URL", "DB_TYPE"];
let d = env.get("EVENT_WEBHOOK_METHOD").unwrap_or("POST");
const REQUIRED: [&str; 3] = ["API_ID", "API_HASH", "PHONE_NUMBER"];
let e = "PYTHON_DOTENV_DISABLED";
#[test]
fn fixture() { let f = "FIXTURE_ONLY_KEY"; }
"""


def universe(issue=()):
    python, kinds, suffixes = m.scan_python(PY_CONFIG)
    rust = m.scan_rust([RS_CONFIG])
    keys = python | rust | set(m.EXPLICIT_KINDS)
    for key in keys:
        kinds[key] = m.EXPLICIT_KINDS.get(key) or kinds.get(key) or m.Kind("generic")
        bounds = m.BOUNDS.get(key)
        if bounds and kinds[key].name in {"int", "float"}:
            kinds[key] = m.Kind(kinds[key].name, kinds[key].secret, kinds[key].vocab, bounds)
    for key in m.BOUNDS:
        kinds.setdefault(key, m.Kind("int", bounds=m.BOUNDS[key]))
    return m.Universe(keys, rust, set(issue), suffixes, kinds)


def env_of(case):
    return {k: v.text for k, v in case.env.items()}


class StaticScanTest(unittest.TestCase):
    def test_python_and_rust_key_sets(self):
        python, kinds, suffixes = m.scan_python(PY_CONFIG)
        self.assertTrue({"DOWNLOAD_MEDIA", "BATCH_SIZE", "SCHEDULE", "CHAT_TYPES", "INCLUDE_CHAT_IDS"} <= python)
        self.assertEqual(kinds["DOWNLOAD_MEDIA"].name, "bool")
        self.assertEqual(kinds["INCLUDE_CHAT_IDS"].name, "ids")
        self.assertEqual(kinds["GLOBAL_INCLUDE_CHAT_IDS"].name, "ids")
        self.assertIn("SESSION_NAME", suffixes)
        self.assertIn("CHAT_TYPES", suffixes)
        rust = m.scan_rust([RS_CONFIG])
        self.assertEqual(rust, {"DOWNLOAD_MEDIA", "SCHEDULE", "DATABASE_URL", "DB_TYPE", "EVENT_WEBHOOK_METHOD"})


class ExtractionTest(unittest.TestCase):
    def setUp(self):
        self.u = universe()

    def test_env_file_base_and_commented_runs(self):
        text = "\n".join(
            [
                "# heading",
                "TELEGRAM_API_ID=your_api_id_here",
                "TRANSCRIPTION_URL=  # read by backup",
                "",
                "# TELEGRAM_PROXY_TYPE=socks5",
                "# TELEGRAM_PROXY_PORT=1080",
                "# prose between runs",
                "# TELEGRAM_PROXY_SECRET=",
                "export SESSION_NAME='a b'",
            ]
        )
        found = m.parse_env_text(self.u, text)
        combos = m.env_combos("env:x", "x", found, ("environ", "dotenv"))
        self.assertEqual([c.name for c in combos], ["env:x#base", "env:x#L5", "env:x#L8"])
        base = {a.key: a for a in combos[0].assignments}
        self.assertEqual(set(base), {"TELEGRAM_API_ID", "TRANSCRIPTION_URL", "SESSION_NAME"})
        self.assertEqual(base["TRANSCRIPTION_URL"].value, "")
        self.assertEqual(base["TRANSCRIPTION_URL"].comment, "  # read by backup")
        self.assertEqual((base["SESSION_NAME"].value, base["SESSION_NAME"].quote), ("a b", "'"))
        self.assertTrue(base["SESSION_NAME"].export)
        self.assertEqual([a.key for a in combos[1].assignments][-2:], ["TELEGRAM_PROXY_TYPE", "TELEGRAM_PROXY_PORT"])

    def test_dotenv_value_cases(self):
        self.assertEqual(m.dotenv_value("  # note"), ("", "", "  # note"))
        self.assertEqual(m.dotenv_value("abc  # c"), ("abc", "", "  # c"))
        self.assertEqual(m.dotenv_value("#x"), ("#x", "", ""))
        self.assertEqual(m.dotenv_value(' "a\\"b" # c'), ('a"b', '"', " # c"))
        self.assertEqual(m.dotenv_value('"a" junk')[0], None)
        self.assertEqual(m.dotenv_value("'open")[0], None)

    def test_compose_forwards_only_supplied_values(self):
        text = """services:
  viewer:
    image: example/telegram-archive-viewer:10
    environment:
      VIEWER_USERNAME:
      VIEWER_TIMEZONE:
      VIEWER_PORT:
      VIEWER_HOST: ""
"""
        project = {"VIEWER_USERNAME": "sample", "VIEWER_TIMEZONE": "", "VIEWER_HOST": "example.invalid"}
        result = m.compose_combos(self.u, "docker-compose.yml", text, project)
        bare, supplied = result.combos
        self.assertEqual({a.key: a.value for a in bare.assignments}, {"VIEWER_HOST": ""})
        self.assertEqual(
            {a.key: a.value for a in supplied.assignments},
            {"VIEWER_USERNAME": "sample", "VIEWER_TIMEZONE": "", "VIEWER_HOST": ""},
        )

    def test_compose(self):
        text = "\n".join(
            [
                "services:",
                "  telegram-backup:",
                "    image: example/telegram-archive:1",
                "    env_file:",
                "      - path: .env",
                "    environment:",
                "      # prose",
                "      TELEGRAM_API_ID: ${TELEGRAM_API_ID}",
                "      SESSION_NAME: ${SESSION_NAME:-telegram_backup}",
                '      SCHEDULE: "0 3 * * *"',
                "      VIEWER_TIMEZONE: ${UNSET-Europe/Madrid}  # comment",
                "      LITERAL: $$HOME",
                "      # TG_ACCOUNT_1_API_ID: ${TG_ACCOUNT_1_API_ID:-}",
                "      # TG_ACCOUNT_1_LABEL: ${TG_ACCOUNT_1_LABEL:-work}",
                "# column zero comment inside services",
                "  # telegram-channel-viewer:",
                "  #   image: example/telegram-archive-viewer:1",
                "  #   environment:",
                "  #     DISPLAY_CHAT_IDS: 224091347,123456789  # ids",
                "  postgres:",
                "    image: postgres:18",
                "    environment:",
                "      POSTGRES_PASSWORD: ${POSTGRES_PASSWORD:?required}",
                "networks:",
                "  n:",
            ]
        )
        result = m.compose_combos(self.u, "docker-compose.yml", text, {"TELEGRAM_API_ID": "123", "SESSION_NAME": ""})
        names = {c.name: c for c in result.combos}
        self.assertIn("compose:telegram-backup:bare", names)
        self.assertIn("compose:telegram-backup:dotenv-example#L13", names)
        self.assertIn("compose:telegram-channel-viewer:commented:bare", names)
        self.assertTrue(any("postgres" in s for s in result.skipped))
        bare = {a.key: a.value for a in names["compose:telegram-backup:bare"].assignments}
        self.assertEqual(bare["TELEGRAM_API_ID"], "")
        self.assertEqual(bare["SESSION_NAME"], "telegram_backup")
        self.assertEqual(bare["SCHEDULE"], "0 3 * * *")
        self.assertEqual(bare["VIEWER_TIMEZONE"], "Europe/Madrid")
        self.assertEqual(bare["LITERAL"], "$HOME")
        with_env = {a.key: a.value for a in names["compose:telegram-backup:dotenv-example"].assignments}
        # env_file contents come first; ${SESSION_NAME:-...} treats the empty .env value as unset.
        self.assertEqual(with_env["TELEGRAM_API_ID"], "123")
        self.assertEqual(with_env["SESSION_NAME"], "telegram_backup")
        variant = {a.key: a.value for a in names["compose:telegram-backup:dotenv-example#L13"].assignments}
        self.assertEqual((variant["TG_ACCOUNT_1_API_ID"], variant["TG_ACCOUNT_1_LABEL"]), ("", "work"))
        viewer = {a.key: a.value for a in names["compose:telegram-channel-viewer:commented:bare"].assignments}
        self.assertEqual(viewer, {"DISPLAY_CHAT_IDS": "224091347,123456789"})

    def test_interpolation_operators(self):
        context = {"SET": "v", "EMPTY": ""}
        cases = {
            "${SET}": "v",
            "${MISSING}": "",
            "${EMPTY:-d}": "d",
            "${EMPTY-d}": "",
            "${MISSING-d}": "d",
            "${SET:+a}": "a",
            "${EMPTY+a}": "a",
            "${EMPTY:+a}": "",
            "$SET/$$": "v/$",
        }
        for text, expected in cases.items():
            with self.subTest(text=text):
                self.assertEqual(m.interpolate(text, context), expected)
        with self.assertRaises(m.InterpolationError):
            m.interpolate("${EMPTY:?x}", context)

    def test_markdown(self):
        text = "\n".join(
            [
                "Set `DOWNLOAD_MEDIA=false` and `BATCH_SIZE=N` here.",
                "Use `TG_ACCOUNT_<N>_CHAT_TYPES=none` per account.",
                "```dotenv",
                "CHAT_TYPES=private,groups,channels",
                "# TG_ACCOUNT_2_CHAT_TYPES=channels",
                "```",
                "```yaml",
                "    environment:",
                "      DISPLAY_CHAT_IDS: -1001234567890",
                "```",
                "```bash",
                "export LOG_LEVEL=DEBUG",
                "docker run -e TELEGRAM_PHONE=+15555550100 \\",
                "  --env=SCHEDULE='0 3 * * *' image",
                "FILL_GAPS=true python -m telegram_archive backup",
                "```",
                "| Variable | Default | Notes |",
                "|---|---|---|",
                "| `BATCH_SIZE` | `100` | rows |",
                "| `SESSION_DIR` | `session` beside `BACKUP_PATH` | dir |",
                "",
            ]
        )
        result = m.markdown_combos(self.u, "doc.md", text)
        by_name = {c.name: {a.key: a.value for a in c.assignments} for c in result.combos}
        self.assertEqual(by_name["md:doc.md#L1"], {"DOWNLOAD_MEDIA": "false", "BATCH_SIZE": "N"})
        self.assertEqual(result.templated, ["doc.md:2: TG_ACCOUNT_<N>_CHAT_TYPES"])
        self.assertEqual(by_name["md:doc.md#L3#base"], {"CHAT_TYPES": "private,groups,channels"})
        self.assertEqual(by_name["md:doc.md#L3#L5"]["TG_ACCOUNT_2_CHAT_TYPES"], "channels")
        self.assertEqual(by_name["md:doc.md#L7#base"], {"DISPLAY_CHAT_IDS": "-1001234567890"})
        self.assertEqual(
            by_name["md:doc.md#L11"],
            {"LOG_LEVEL": "DEBUG", "TELEGRAM_PHONE": "+15555550100", "SCHEDULE": "0 3 * * *", "FILL_GAPS": "true"},
        )
        self.assertEqual(by_name["md:doc.md#L19:default"], {"BATCH_SIZE": "100"})
        self.assertNotIn("md:doc.md#L20:default", by_name)

    def test_sources_never_include_a_real_env(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for name in (".env", ".env.local", "prod.env", ".env.example", "README.md", "docker-compose.override.yml"):
                (root / name).write_text("X=1\n", encoding="utf-8")
            (root / "docker-compose.yml").write_text("services:\n", encoding="utf-8")
            names = sorted(p.name for p in m.source_files(root))
            self.assertEqual(names, [".env.example", "README.md", "docker-compose.yml"])


class SynthesisTest(unittest.TestCase):
    def setUp(self):
        self.u = universe()

    def synth(self, key, value):
        return m.synthesize(self.u, key, value)

    def test_originals_never_survive(self):
        originals = {
            "TELEGRAM_PHONE": "+15555550100",
            "TELEGRAM_API_HASH": "0123456789abcdef0123456789abcdef",
            "TELEGRAM_API_ID": "1234567",
            "TELEGRAM_PROXY_ADDR": "proxy.internal.lan",
            "TELEGRAM_PROXY_SECRET": "dd0123456789abcdef0123456789abcdef",
            "EVENT_WEBHOOK_URL": "https://user:pw@hooks.internal.lan:8443/token/abc?x=1",
            "EVENT_WEBHOOK_HEADERS": '{"Authorization": "Bearer abc123def"}',
            "TRANSCRIPTION_WEBHOOK_SECRET": "whsec_test_value",
            "TG_ACCOUNT_2_LABEL": "alice-work",
            "BACKUP_PATH": "/srv/alice/archive",
            "DISPLAY_CHAT_IDS": "-1001234567890, 224091347,-5550001",
            "SKIP_TOPIC_IDS": "-1001234567890:42",
            "VAPID_CONTACT": "mailto:alice@home.lan",
            "TRANSCRIPTION_HOTWORDS": "Alice,Project Falcon",
            "MEDIA_OPEN_CMD": "open -a Preview {path}",
        }
        for key, value in originals.items():
            with self.subTest(key=key):
                text = self.synth(key, value).text
                for token in re.findall(r"[A-Za-z0-9]{4,}", value):
                    if token.lower() in {"https", "mailto", "authorization", "bearer", "whsec"}:
                        continue
                    self.assertNotIn(token, text)
                self.assertEqual(self.synth(key, value).text, text, "deterministic")

    def test_shapes_are_kept(self):
        self.assertEqual(self.synth("TELEGRAM_API_ID", "your_api_id_here").shape, "api-id-placeholder")
        self.assertTrue(self.synth("TELEGRAM_API_ID", "1234567").text.isdigit())
        ids = self.synth("DISPLAY_CHAT_IDS", "-1001234567890, 224091347,-5550001,abc,none").text.split(",")
        self.assertTrue(ids[0].startswith("-100") and len(ids[0]) == 14)
        self.assertTrue(ids[1].startswith(" ") and ids[1].strip().isdigit() and len(ids[1].strip()) == 9)
        self.assertTrue(ids[2].startswith("-") and len(ids[2]) == 8)
        self.assertFalse(ids[3].lstrip("-").isdigit())
        self.assertEqual(ids[4], "none")
        url = self.synth("EVENT_WEBHOOK_URL", "https://u:p@hooks.internal.lan:8443/a/b?x=1").text
        self.assertRegex(url, r"^https://u\d+:p\d+@h\d+\.example\.invalid:\d+/p\d+/p\d+\?q\d+=v$")
        self.assertEqual(self.synth("EVENT_WEBHOOK_URL", "https://").text, "https://")
        self.assertRegex(self.synth("TRANSCRIPTION_URL", "http://[2001:db8::1").text, r"^http://\[2001:db8::[0-9a-f]+$")
        self.assertEqual(self.synth("BACKUP_PATH", "/data/backups/").text.count("/"), 3)
        self.assertTrue(self.synth("BACKUP_PATH", "/data/backups").text.startswith(m.ROOT_TOKEN + "/"))
        self.assertTrue(self.synth("BACKUP_PATH", "../x").text.startswith("../"))
        secret = self.synth("TELEGRAM_PROXY_SECRET", "dd0123456789abcdef0123456789abcdef").text
        self.assertRegex(secret, r"^dd[0-9a-f]{32}$")
        self.assertEqual(self.synth("TRANSCRIPTION_WEBHOOK_SECRET", "whsec_abc").text[:6], "whsec_")
        self.assertFalse(self.synth("TRANSCRIPTION_WEBHOOK_SECRET", "abc").text.startswith("whsec_"))
        headers = json.loads(self.synth("EVENT_WEBHOOK_HEADERS", '{"Authorization": "x", "X-N": 1}').text)
        self.assertEqual((set(headers), headers["X-N"]), ({"Authorization", "X-N"}, 1))
        self.assertEqual(self.synth("EVENT_WEBHOOK_HEADERS", "{not json").shape, "headers-invalid-json")
        cron = self.synth("SCHEDULE", "*/15 3 * * 1-5").text.split()
        self.assertEqual((cron[0][:2], cron[2], cron[3]), ("*/", "*", "*"))
        self.assertRegex(cron[4], r"^\d-\d$")
        self.assertEqual(self.synth("SCHEDULE", "hourly").shape, "cron-invalid")

    def test_vocabularies_kept_and_unknown_tokens_replaced(self):
        self.assertEqual(self.synth("LOG_LEVEL", "WARN").text, "WARN")
        self.assertEqual(self.synth("LOG_LEVEL", "verbose").shape, "vocab-unknown")
        self.assertEqual(self.synth("CHAT_TYPES", "private, Groups").text, "private, Groups")
        mixed = self.synth("DOWNLOAD_MEDIA_TYPES", "photo,gif").text.split(",")
        self.assertEqual(mixed[0], "photo")
        self.assertNotIn("gif", mixed[1])
        self.assertEqual(self.synth("DOWNLOAD_MEDIA", " Yes ").text, " Yes ")
        self.assertEqual(self.synth("DOWNLOAD_MEDIA", "maybe").shape, "bool-invalid")
        self.assertEqual(self.synth("VIEWER_TIMEZONE", "Europe/Madrid").text, "Europe/Madrid")
        self.assertEqual(self.synth("VIEWER_TIMEZONE", "Mars/Olympus").text, "Synthetic/Unknown_Zone")
        self.assertEqual(
            self.synth("DOWNLOAD_DOCUMENT_MIME_TYPES", "application/pdf; q=1").text, "application/pdf; q=1"
        )
        self.assertEqual(self.synth("BATCH_SIZE", "").shape, "empty")
        self.assertEqual(self.synth("BATCH_SIZE", "  ").text, "  ")

    def test_bounds_are_respected(self):
        def value(key, text):
            return int(self.synth(key, text).text.replace("_", ""))

        self.assertLess(value("PARALLEL_DOWNLOAD_CONNECTIONS", "1"), 2)
        self.assertGreaterEqual(value("PARALLEL_DOWNLOAD_CONNECTIONS", "1"), 0)
        self.assertEqual(value("PARALLEL_DOWNLOAD_CONNECTIONS", "2"), 2)
        self.assertTrue(2 < value("PARALLEL_DOWNLOAD_CONNECTIONS", "5") < 8)
        self.assertEqual(value("PARALLEL_DOWNLOAD_CONNECTIONS", "8"), 8)
        self.assertGreater(value("PARALLEL_DOWNLOAD_CONNECTIONS", "9"), 8)
        self.assertIn(value("PARALLEL_DOWNLOAD_PART_SIZE_KB", "64"), m.PART_SIZES)
        self.assertNotIn(value("PARALLEL_DOWNLOAD_PART_SIZE_KB", "100"), m.PART_SIZES)
        self.assertGreater(value("STATS_CALCULATION_HOUR", "24"), 23)
        self.assertLess(value("TELEGRAM_PROXY_PORT", "0"), 1)
        self.assertGreater(value("TELEGRAM_PROXY_PORT", "70000"), 65535)
        self.assertLess(value("MASS_OPERATION_THRESHOLD", "-3"), 0)
        self.assertEqual(self.synth("BATCH_SIZE", "1_000").text.count("_"), 1)
        self.assertEqual(self.synth("BATCH_SIZE", "007").text[:2], "00")
        self.assertEqual(self.synth("DATABASE_TIMEOUT", "nan").text, "nan")
        self.assertRegex(self.synth("DATABASE_TIMEOUT", "2.50").text, r"^\d\.\d\d$")
        self.assertEqual(self.synth("BATCH_SIZE", "1.5").shape, "int-invalid-decimal")


class CaseTest(unittest.TestCase):
    def test_issue_combinations(self):
        groups = m.issue_groups(HERE.with_name("issue-groups.json"))
        self.assertEqual(len(groups), 30)
        universe = m.Universe(set(), set(), set(), set(), {})
        cases = list(m.grouped_cases(universe, groups, ["environ", "dotenv"]))
        self.assertEqual(len(cases), 60)
        for group, case in zip(groups, cases[::2], strict=True):
            self.assertEqual(set(group) | {"BACKUP_PATH"}, set(case.env))
            self.assertIn(m.ROOT_TOKEN, case.env["BACKUP_PATH"].text)
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp, "groups.json")
            for bad in [[], [[]], [["EXAMPLE=value"]], [["PATH"]], [["PYTHONPATH"]], [[42]]]:
                path.write_text(json.dumps(bad))
                with self.assertRaises(ValueError):
                    m.issue_groups(path)

    def test_issue_keys(self):
        with tempfile.TemporaryDirectory() as tmp:
            good = Path(tmp, "keys.txt")
            good.write_text(
                "# from issue 641\nSYNC_DELETIONS_EDITS_OLDER_PER_RUN\nDATABASE_DIR  # 378\n\n", encoding="utf-8"
            )
            self.assertEqual(m.read_issue_keys([good]), ["DATABASE_DIR", "SYNC_DELETIONS_EDITS_OLDER_PER_RUN"])
            for bad in ("DATABASE_DIR=/x\n", "lowercase_key\n", "TWO KEYS\n"):
                Path(tmp, "bad.txt").write_text(bad, encoding="utf-8")
                with self.subTest(bad=bad), self.assertRaises(ValueError):
                    m.read_issue_keys([Path(tmp, "bad.txt")])
        u = universe(issue={"DATABASE_DIR"})
        cases = m.build_cases(u, m.Extraction())
        self.assertEqual(len(cases), len(m.ISSUE_VALUES))
        self.assertTrue(all(c.name.startswith("issue:DATABASE_DIR:") for c in cases))
        self.assertTrue(all("BACKUP_PATH" in c.harness for c in cases))

    def test_harness_keys_dropped_and_duplicates_merged(self):
        u = universe()
        combos = [
            m.Combo("a", "a.md", [m.Assignment("PATH", "/evil", 1), m.Assignment("BATCH_SIZE", "5", 1)]),
            m.Combo("b", "b.md", [m.Assignment("BATCH_SIZE", "5", 3)]),
        ]
        cases = m.build_cases(u, m.Extraction(combos))
        self.assertEqual(len(cases), 1)
        self.assertEqual(cases[0].dropped, ["PATH"])
        self.assertIn("b.md (b)", cases[0].sources)
        self.assertNotIn("PATH", cases[0].env)

    def test_unsafe_paths(self):
        jail = Path("/scratch/c0")

        def case(env):
            c = m.Case("x", [], "environ", {k: m.Synthetic(v, False, "t") for k, v in env.items()})
            m.finish(c)
            return c

        self.assertEqual(m.unsafe_paths(case({}), jail), "")
        self.assertEqual(m.unsafe_paths(case({"BACKUP_PATH": ""}), jail), "")
        self.assertTrue(m.unsafe_paths(case({"BACKUP_PATH": "../../../x"}), jail))
        self.assertTrue(m.unsafe_paths(case({"SESSION_DIR": "/elsewhere"}), jail))
        self.assertTrue(m.unsafe_paths(case({"DATABASE_DIR": "../../.."}), jail))
        self.assertEqual(m.unsafe_paths(case({"DATABASE_PATH": m.ROOT_TOKEN + "/db/x.db"}), jail), "")

    def test_refs_and_dotenv_rendering(self):
        env = {
            "TELEGRAM_API_ID": m.Synthetic("1_234_567", True, "t"),
            "TELEGRAM_PROXY_SECRET": m.Synthetic("DD" + "AB" * 16, True, "t"),
            "TRANSCRIPTION_HOTWORDS": m.Synthetic("word1, word2", True, "t"),
            "EVENT_WEBHOOK_HEADERS": m.Synthetic('{"A": "hv1"}', True, "t"),
            "SESSION_NAME": m.Synthetic("it's", False, "t"),
            "TRANSCRIPTION_URL": m.Synthetic("", True, "t"),
            "BACKUP_PATH": m.Synthetic(m.ROOT_TOKEN + "/b", False, "t"),
        }
        case = m.Case("x", [], "dotenv", env, quotes={"SESSION_NAME": "'"}, comments={"TRANSCRIPTION_URL": "  # note"})
        case.exports.add("SESSION_NAME")
        refs = m.refs_table(case, "/R")
        for form in ("1234567", "ab" * 16, "word1", "word2", "hv1"):
            self.assertIn(form, refs)
        self.assertFalse(any(v.startswith("SESSION_NAME") or v.startswith("BACKUP_PATH") for v in refs.values()))
        text = m.render_dotenv(case, "/R")
        self.assertIn("export SESSION_NAME='it\\'s'", text)
        self.assertIn("TRANSCRIPTION_URL=  # note", text)
        self.assertIn("BACKUP_PATH=/R/b", text)


class CompareTest(unittest.TestCase):
    def run_of(self, projection, created=()):
        return m.Run(projection, tuple(created))

    def test_planted_differences_are_reported(self):
        base = {"outcome": "ok", "a": 1, "b": {"c": [1, 2], "d": True}, "e": 60.0}
        same = json.loads(json.dumps(base))
        same["e"] = 60
        self.assertEqual(m.compare(self.run_of(base), self.run_of(same)), [])
        plants = {
            "bool for int": (("b", "d"), 1),
            "list order": (("b", "c"), [2, 1]),
            "value": (("a",), 2),
            "string for number": (("a",), "1"),
        }
        for label, (path, value) in plants.items():
            other = json.loads(json.dumps(base))
            target = other
            for part in path[:-1]:
                target = target[part]
            target[path[-1]] = value
            with self.subTest(label=label):
                paths = [d[0] for d in m.compare(self.run_of(base), self.run_of(other))]
                self.assertTrue(paths)
                self.assertTrue(all(p.startswith(".".join(path)) for p in paths), paths)
        missing = dict(base)
        del missing["a"]
        self.assertEqual(m.compare(self.run_of(base), self.run_of(missing))[0][0], "a")
        created = m.compare(self.run_of(base, ["w/backups/"]), self.run_of(base, ["w/backups/", "w/media/"]))
        self.assertEqual([d[0] for d in created], ["created"])

    def test_outcome_mismatch_reports_only_outcome_and_error(self):
        ok = {"outcome": "ok", "a": 1}
        error = {"outcome": "error", "error": {"kind": "invalid", "names": ["BATCH_SIZE"]}}
        changes = m.compare(self.run_of(ok), self.run_of(error))
        self.assertEqual([c[0] for c in changes], ["outcome", "error"])
        names = m.compare(
            self.run_of(error), self.run_of({"outcome": "error", "error": {"kind": "invalid", "names": []}})
        )
        self.assertEqual([c[0] for c in names], ["error.names"])

    def test_error_names_never_carry_values(self):
        known = {"DOWNLOAD_MEDIA", "TELEGRAM_PROXY_PORT"}
        message = "Invalid boolean value for DOWNLOAD_MEDIA: SECRET_VALUE_HERE and TG_ACCOUNT_3_* TELEGRAM_PROXY_PORT"
        self.assertEqual(m.error_names(message, known), ["DOWNLOAD_MEDIA", "TELEGRAM_PROXY_PORT", "TG_ACCOUNT_3_*"])

    def test_reference_error_names_identify_only_the_rejected_setting(self):
        known = {"CHAT_TYPES", "CHAT_IDS", "SESSION_NAME"}
        self.assertEqual(
            m.error_names("Invalid chat types: {'SESSION_NAME'}. Valid options are: {}", known), ["CHAT_TYPES"]
        )
        message = "Unrecognized account variable 'TG_ACCOUNT_1_API_HASH_FILE'. Expected TG_ACCOUNT_<N>_API_ID / _SESSION_NAME, _CHAT_TYPES, _CHAT_IDS"
        self.assertEqual(m.error_names(message, known), ["TG_ACCOUNT_1_API_HASH_FILE"])
        self.assertEqual(m.error_names("Invalid CHAT_IDS and CHAT_TYPES", known), ["CHAT_IDS", "CHAT_TYPES"])

    def test_projector_redacts(self):
        p = m.Projector("/J/w", "/J", {"known-secret": "K.0"})
        self.assertEqual(p.secret("known-secret"), {"ref": "K.0"})
        self.assertEqual(p.secret("unknown"), {"other": 7})
        self.assertEqual(p.secret(""), "")
        self.assertIsNone(p.secret(None))
        self.assertEqual(p.path("/J/w/backups"), "{ROOT}/backups")
        self.assertEqual(p.path("/J/session"), "{JAIL}/session")
        self.assertEqual(p.path("/etc"), {"outside": True})


class FakeConfig:
    """Every attribute python_projection reads, so its field names can be checked."""

    def __init__(self):
        empty = set()
        for name in m.FILTER_FIELDS:
            setattr(self, name, empty)
        self.chat_types = ["private"]
        self.telegram_proxy = {"proxy_type": "socks5", "addr": "a", "port": 1, "rdns": False}
        self.accounts = [type("A", (), {"index": 1, "api_id": 1, "api_hash": "h", "phone": "p", "label": "l"})()]
        self.accounts[0].session_name, self.accounts[0].session_path = "s", "/J/w/s"
        self.account_filters = {1: self}
        for name in ("backup_path", "media_path", "database_path", "session_dir", "session_path"):
            setattr(self, name, "/J/w/x")
        self.download_media_types = self.download_document_mime_types = self.download_document_mime_extensions = empty
        self.skip_topic_ids = {}
        self.event_webhook_headers = {}
        self.event_webhook_events = self.event_webhook_chat_ids = self.transcription_types = empty
        self.transcription_hotwords = self.transcription_priority_chat_ids = []
        self.display_chat_ids = empty
        self.log_level = 20

    def __getattr__(self, name):
        if name.startswith("get_") or name == "validate_credentials":
            return lambda: 0
        return 0


class ProjectionParityTest(unittest.TestCase):
    @unittest.skipUnless(PROBE_SOURCE.is_file(), "Rust probe source not installed")
    def test_field_names_match_the_rust_probe(self):
        module = type("M", (), {"sync_deletions_edits_window": staticmethod(lambda c: 0.0)})
        module.sync_deletions_edits_older_budget = staticmethod(lambda c: 0)
        projection = m.python_projection(FakeConfig(), module, m.Projector("/J/w", "/J", {}))
        projection["warnings"] = {"config": 0, "dotenv": 0}

        def keys(value):
            if isinstance(value, dict):
                return set(value) | {k for v in value.values() for k in keys(v)}
            if isinstance(value, list):
                return {k for v in value for k in keys(v)}
            return set()

        python = keys(projection) - {"other", "ref", "outside"}
        source = PROBE_SOURCE.read_text(encoding="utf-8")
        body = source[source.index("fn filters(") : source.index("fn error(")]
        rust = set(re.findall(r'"([a-z_]+)":', body))
        self.assertEqual(python, rust)


PROBE = os.environ.get("TA_CONFIG_PROBE")
CHECKOUT = m.default_checkout()


@unittest.skipUnless(PROBE and CHECKOUT, "set TA_CONFIG_PROBE to a built config_probe inside a checkout")
class EndToEndTest(unittest.TestCase):
    def main(self, candidate, *cases):
        args = ["--checkout", str(CHECKOUT), "--candidate", str(candidate), "--transport", "environ"]
        for case in cases:
            args += ["--case", case]
        out = io.StringIO()
        with redirect_stdout(out):
            code = m.main(args)
        return code, out.getvalue()

    def test_example_base_runs(self):
        # A fully commented example has no active base. Select a real documented case in either layout.
        universe = m.load_universe(CHECKOUT, set())
        cases = m.build_cases(universe, m.extract(universe, CHECKOUT), ("environ",))
        examples = [case.name for case in cases if case.name.startswith("env:.env.example#")]
        self.assertTrue(examples)
        code, out = self.main(PROBE, examples[0])
        self.assertIn(code, {0, 1}, out)
        self.assertNotIn("INVALID", out)

    def test_planted_probe_mismatch_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            wrapper = Path(tmp, "planted")
            wrapper.write_text(
                f"#!/bin/sh\n'{Path(PROBE).resolve()}' | sed 's/\"batch_size\":[0-9-]*/\"batch_size\":-7/'\n",
                encoding="utf-8",
            )
            wrapper.chmod(wrapper.stat().st_mode | stat.S_IXUSR)
            # A full example can legitimately fail config validation on both
            # sides, in which case there is no batch_size to perturb. The
            # first chat-selection recipe validates; find it by name, not by
            # line, so a docs edit above it cannot break this test.
            universe = m.load_universe(CHECKOUT, set())
            cases = m.build_cases(universe, m.extract(universe, CHECKOUT), ("environ",))
            prefix = "md:docs/configuration/choosing-chats.md#"
            recipe = next(c.name for c in cases if c.name.startswith(prefix) and c.name.endswith("#base"))
            code, out = self.main(wrapper, recipe)
        self.assertEqual(code, 1, out)
        self.assertIn(f"DIFF {recipe} batch_size", out)


if __name__ == "__main__":
    unittest.main()
