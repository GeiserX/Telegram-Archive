# SPDX-License-Identifier: GPL-3.0-or-later
"""Small offline checks. No archive, Rust build or running viewer required."""

import io
import os
import shutil
import subprocess
import sys
import unittest
from contextlib import redirect_stderr
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest.mock import Mock, patch

from rust.parity.bench import __main__ as bench
from rust.parity.bench import common, replay, viewer


class BenchmarkTests(unittest.TestCase):
    def require_tools(self, *, children=False):
        """Fail, not skip, so that a box without them does not look green."""
        if not sys.platform.startswith("linux"):
            return
        missing = []
        if not Path(common.GNU_TIME).exists():
            missing.append(f"needs {common.GNU_TIME}")
        if children and not Path(f"/proc/self/task/{os.getpid()}/children").exists():
            missing.append("needs /proc/<pid>/task/<pid>/children (kernel option CONFIG_PROC_CHILDREN)")
        if missing:
            self.fail("; ".join(missing))

    def test_nearest_rank(self):
        self.assertEqual(common.stats(range(20, 0, -1)), {"n": 20, "median": 10.5, "p95": 19})
        self.assertEqual(common.stats([5, 1, 2]), {"n": 3, "median": 2, "p95": 5})

    def test_arguments(self):
        for options in ([], ["--python-only", "--trials", "2"], ["--python-only", "--replay", "--rounds", "1"]):
            with self.subTest(options=options), redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
                bench.arguments(options)

    def test_isolation(self):
        with patch.dict(os.environ, DATABASE_URL="unused", VIEWER_PASSWORD="unused", HTTPS_PROXY="unused"):
            env = common.environment(Path.cwd())
        self.assertFalse({"DATABASE_URL", "VIEWER_PASSWORD", "HTTPS_PROXY"} & env.keys())
        self.assertEqual(env["PYTHON_DOTENV_DISABLED"], "1")
        self.assertEqual(env["PATH"], "")

    def test_warmup_and_validation(self):
        routes = {"accounts": "/api/accounts"}
        payload = b'{"accounts":[{"a":1,"b":2}]}'
        reordered = b'{"accounts":[{"b":2,"a":1}]}'
        with patch.object(viewer, "get", side_effect=[payload, reordered, payload]) as request:
            samples, _ = viewer.exercise(None, routes, 2, {})
        self.assertEqual(request.call_count, 3)
        self.assertEqual(len(samples["accounts"]), 2)
        for invalid in (b'{"accounts":[]}', b'{"accounts":[{"a":true,"b":2}]}'):
            with patch.object(viewer, "get", side_effect=[payload, invalid]), self.assertRaises(ValueError):
                viewer.exercise(None, routes, 1, {})

    def test_v10_shape_normalization(self):
        routes = {
            "chats": "/api/chats?limit=50",
            "search": "/api/search/messages?q=the&limit=20",
        }
        py_chats = (
            b'{"chats":[{"id":1,"is_forum":0,"is_archived":1,"last_message_date":"2026-01-15T12:00:00"}],"has_more":0}'
        )
        rs_chats = b'{"chats":[{"id":1,"is_forum":false,"is_archived":true,"last_message_date":"2026-01-15T12:00:00Z"}],"has_more":false}'
        py_search = b'{"results":[{"id":1,"date":"2026-01-15T12:00:00","is_deleted":0,"chat":{"is_forum":1}}],"has_more":0,"indexed":1,"total_capped":0}'
        rs_search = b'{"results":[{"id":1,"date":"2026-01-15T12:00:00Z","is_deleted":false,"chat":{"is_forum":true}}],"has_more":false,"indexed":true,"total_capped":false}'
        expected = {}
        with patch.object(viewer, "get", side_effect=[py_chats, py_search]):
            viewer.exercise(None, routes, 0, expected, python=True)
        with patch.object(viewer, "get", side_effect=[rs_chats, rs_search]):
            viewer.exercise(None, routes, 0, expected, python=False)
        # Skipping normalization on Python's 9.x response must fail against Rust's v10 response.
        unnormalized = {}
        with patch.object(viewer, "get", side_effect=[py_chats, py_search]):
            viewer.exercise(None, routes, 0, unnormalized, python=False)
        with patch.object(viewer, "get", side_effect=[rs_chats, rs_search]), self.assertRaises(ValueError):
            viewer.exercise(None, routes, 0, unnormalized, python=False)

    def test_http_failure(self):
        client = Mock()
        client.getresponse.return_value.status = 404
        with self.assertRaisesRegex(RuntimeError, "404"):
            viewer.get(client, "/api/chats")

    def test_alternation_cleanup_and_pooled_samples(self):
        args = bench.arguments(["--binary", sys.executable, "--rounds", "2"])
        homes = []

        def trial(binary, home, *rest):
            homes.append(home)
            self.assertEqual(list(home.iterdir()), [])
            return {"startup_ms": len(homes)}, {"chats": [1, 2]}

        with (
            TemporaryDirectory() as tmp,
            patch.object(bench.shutil, "disk_usage", return_value=SimpleNamespace(free=12 * 1024**3)),
            patch.object(viewer, "prepare", return_value=(None, {}, {})),
            patch.object(viewer, "trial", side_effect=trial),
            patch.object(bench, "version", return_value="test"),
            redirect_stderr(io.StringIO()),
        ):
            result = bench.run(args, Path(tmp))
            self.assertFalse(any(home.exists() for home in homes))
        self.assertEqual([r["engine"] for r in result["trials"]], ["python", "rust"] * 3)
        self.assertEqual(result["summary"]["python"]["latency_ms"]["chats"]["n"], 6)
        self.assertEqual(result["summary"]["rust"]["startup_ms"]["median"], 4)

    def test_replay_rejects_different_checkpoint(self):
        self.require_tools()
        with TemporaryDirectory() as tmp:
            home = Path(tmp)
            fixture = home / "fixtures/history.json"
            (home / "reference.py").write_text('print("[]")')
            backup = SimpleNamespace(DEFAULT_FIXTURE=fixture, snapshot=Mock(return_value=["changed"]))
            with self.assertRaisesRegex(ValueError, "differs at resume"):
                replay.trial(None, home, backup, ["resume"], {"resume": ["original"]})
            backup.snapshot.assert_called_once_with(home / "archive", [], {})

    def test_reap_and_cleanup(self):
        self.require_tools(children=True)
        with TemporaryDirectory() as tmp:
            home = Path(tmp)
            with common.launch([sys.executable, "-c", "pass"], home, common.environment(home)) as (child, _):
                self.assertGreater(common.reap(child, 10), 0)
            command = [sys.executable, "-c", "import time; time.sleep(60)"]
            with common.launch(command, home, common.environment(home)) as (child, _):
                self.assertGreater(common.reap(child, 10, stop=True), 0)
            with (
                redirect_stderr(io.StringIO()),
                self.assertRaises(TimeoutError),
                common.launch(command, home, common.environment(home)) as (child, _),
            ):
                common.reap(child, 0)
            self.assertIsNotNone(child.returncode)

    def test_reap_excludes_parent_memory_after_large_allocation(self):
        self.require_tools()
        true_bin = shutil.which("true") or "/usr/bin/true"
        probe = (
            "from pathlib import Path; "
            "from tempfile import TemporaryDirectory; "
            "from rust.parity.bench import common; "
            "buf = bytearray(500 * 1024 * 1024); "
            "buf[::4096] = b'\\x01' * (len(buf) // 4096); "
            "tmp = TemporaryDirectory(); "
            "home = Path(tmp.name); "
            f"ctx = common.launch([{true_bin!r}], home, common.environment(home)); "
            "child, _ = ctx.__enter__(); "
            "peak = common.reap(child, 10); "
            "ctx.__exit__(None, None, None); "
            "tmp.cleanup(); "
            "print(peak)"
        )
        env = os.environ | {"PYTHONPATH": str(common.ROOT)}
        out = subprocess.check_output([sys.executable, "-c", probe], env=env, text=True, timeout=60)
        peak = int(out.strip().splitlines()[-1])
        self.assertGreater(peak, 0)
        self.assertLess(peak, 20 * 1024 * 1024, f"peak={peak} bytes after 500 MiB parent alloc")

    def test_reap_reports_fast_target_memory_spike(self):
        self.require_tools()
        with TemporaryDirectory() as tmp:
            home = Path(tmp)
            spike = "b = bytearray(64 * 1024 * 1024); b[::4096] = b'\\x01' * (len(b) // 4096)"
            with common.launch([sys.executable, "-c", spike], home, common.environment(home)) as (child, _):
                peak = common.reap(child, 10)
            self.assertGreaterEqual(peak, 50 * 1024 * 1024, f"peak={peak} bytes for 64 MiB spike")


if __name__ == "__main__":
    unittest.main()
