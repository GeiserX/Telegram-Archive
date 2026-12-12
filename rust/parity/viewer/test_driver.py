# SPDX-License-Identifier: GPL-3.0-or-later
"""Negative controls for the runner. No service or archive needed."""

import base64
import io
import subprocess
import tempfile
import unittest
from contextlib import ExitStack, nullcontext, redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import MagicMock, patch

import httpx

from . import __main__ as driver
from .provider import REDIRECT, Provider
from .scenarios import CALLBACK, EPOCH, Case, Scenario, full_scenarios, get, scenarios
from .wire import Peer, compare


class DriverTests(unittest.TestCase):
    def test_start_waits_for_bind_and_rejects_early_exit(self):
        with (
            tempfile.TemporaryDirectory() as tmp,
            patch.object(driver.socket, "socket") as socket,
            patch.object(driver.subprocess, "Popen") as launch,
            patch.object(driver, "ready") as ready,
        ):
            root = Path(tmp)
            (root / "fixture").mkdir()
            socket.return_value.__enter__.return_value.getsockname.return_value = (driver.HOST, 12345)
            child = launch.return_value
            child.poll.return_value = 0
            with self.assertRaisesRegex(RuntimeError, "before teardown"), ExitStack() as stack:
                port = driver.start(stack, ["viewer"], root / "home", root / "fixture", "test", b"key", False, {})
                self.assertEqual(port, 12345)
                ready.assert_called_once_with(child, port)

    def test_quiet_write_requires_a_marker_and_no_duplicate(self):
        from .workflow_checks import ViewerWorkflows

        check = ViewerWorkflows()
        check.db = MagicMock()
        peer = Peer("http://127.0.0.1", b"sample")
        self.addCleanup(peer.close)
        peer.socket = MagicMock()
        check.peer = peer
        pin = '{"type":"pin","chat_ref":"sample-room","message_ids":[1],"pinned":true}'
        with patch.object(peer, "step", side_effect=lambda case: {"event": peer.receive("pin")}):
            peer.socket.recv.side_effect = [TimeoutError()]
            with self.assertRaises(TimeoutError):
                check.assert_quiet_after_pin()
            for extra in (pin, '{"type":"edit","message_id":1}'):
                peer.socket.recv.side_effect = [pin, extra]
                with self.assertRaisesRegex(AssertionError, "unexpected frame"):
                    check.assert_quiet_after_pin()
            peer.socket.recv.side_effect = [pin, TimeoutError()]
            check.assert_quiet_after_pin()

    def capture(self, response, case=None):
        with patch.object(httpx.Client, "request", return_value=response):
            peer = Peer("http://127.0.0.1", b"sample")
            try:
                return peer.step(case or get("/api/health"))
            finally:
                peer.close()

    def test_planted_response_differences(self):
        reference = self.capture(httpx.Response(200, json={"items": [True, 2, None]}))
        for changed in [[False, 2, None], [1, 2, None], [True, 2.0, None], [True, None, 2], [True, 2]]:
            with self.subTest(changed=changed), self.assertRaisesRegex(AssertionError, "body.items"):
                compare(reference, self.capture(httpx.Response(200, json={"items": changed})))
        with self.assertRaisesRegex(AssertionError, "different fields"):
            compare({"optional": None}, {})

    def test_missing_endpoint_even_on_both_sides(self):
        with self.assertRaisesRegex(AssertionError, "expected 200, received 404"):
            self.capture(httpx.Response(404, json={"detail": "Not Found"}))

    def test_redirect_cookie_and_bytes(self):
        for first, second in [
            ({"location": "/one"}, {"location": "/two"}),
            ({"set-cookie": "a=1; Secure"}, {"set-cookie": "a=1; HttpOnly"}),
        ]:
            with self.assertRaisesRegex(AssertionError, "headers"):
                compare(
                    self.capture(httpx.Response(200, headers=first)), self.capture(httpx.Response(200, headers=second))
                )
        with self.assertRaisesRegex(AssertionError, "body"):
            compare(self.capture(httpx.Response(200, content=b"ab")), self.capture(httpx.Response(200, content=b"ba")))

    def test_socket_event_order_and_close(self):
        with self.assertRaises(AssertionError):
            compare([{"type": "pin"}, {"type": "delete"}], [{"type": "delete"}, {"type": "pin"}])
        with self.assertRaises(AssertionError):
            compare({"close": [4001, "expired"]}, {"close": [1000, "expired"]})

    def test_inventory_drift(self):
        suite = [Scenario("probe", [get("/a"), Case("POST", CALLBACK, 204)])]
        route = ("application", "GET", "/a")
        callback = ("application", "POST", CALLBACK)
        self.assertEqual(driver.inventory([route], suite, False), {("GET", "/a")})
        driver.inventory([route, callback], suite, True)
        for changed in [
            [],
            [route, route],
            [route, callback],
            [("application", "PUT", "/a")],
            [route, ("application", "GET", "/new")],
        ]:
            with self.subTest(changed=changed), self.assertRaises(ValueError):
                driver.inventory(changed, suite, False)

    def test_recipe_counts(self):
        suite = list(scenarios("sample"))
        cases = [step for scenario in suite for step in scenario.steps]
        for step in cases:
            self.assertNotIn("{", step.url)
        self.assertEqual(len({step.operation for step in cases if not step.extra}), 75)
        self.assertEqual(
            len({step.url for step in cases if step.target == "/static/{path}" and step.status == 200}), 23
        )

    def test_shared_errors_are_not_success(self):
        route = ("GET", "/a")
        missing = driver.gaps({False: {route}, True: {route}}, [get("/a", 404)], False)
        self.assertIn("success GET /a", missing)

    def test_strict_matrix_and_self_check(self):
        def finish(root, scenario, suite, candidate, password, key, seen, passed, verbose, create):
            self.assertEqual(root.name == "postgresql", create is not None)
            seen[scenario.callback] = {case.operation for item in suite for case in item.steps if not case.extra}
            passed.extend(scenario.steps)

        for flags, status in [(["--binary", __file__], 0), (["--self-check"], 1)]:
            output = io.StringIO()
            with (
                self.subTest(flags=flags),
                patch("sys.argv", ["viewer", "--full", *flags]),
                redirect_stdout(output),
                patch.object(driver, "prepare"),
                patch.object(driver.postgres, "cluster", return_value=nullcontext(object())),
                patch.object(driver, "exercise", side_effect=finish) as exercise,
            ):
                self.assertEqual(driver.main(), status, output.getvalue())
                self.assertEqual(exercise.call_count, 2 * len(driver.REQUIRED))
                self.assertEqual("external Rust candidate" in output.getvalue(), status == 1)
                for backend in ("sqlite", "postgresql"):
                    for item in driver.REQUIRED:
                        self.assertIn(f"{backend}/{item} passed=", output.getvalue())

    def test_strict_rejects_passing_partial_matrix(self):
        def finish(root, scenario, suite, candidate, password, key, seen, passed, verbose, create):
            seen[scenario.callback] = {case.operation for case in scenario.steps if not case.extra}
            passed.extend(scenario.steps)

        for flags, status in [([], 0), (["--full"], 1)]:
            output = io.StringIO()
            with (
                self.subTest(flags=flags),
                patch("sys.argv", ["viewer", "--binary", __file__, *flags]),
                redirect_stdout(output),
                patch.object(driver, "prepare"),
                patch.object(driver, "full_scenarios", scenarios),
                patch.object(driver.postgres, "cluster", return_value=nullcontext(object())) as cluster,
                patch.object(driver, "exercise", side_effect=finish),
            ):
                self.assertEqual(driver.main(), status)
                self.assertIn("postgresql", output.getvalue())
                self.assertIn("legacy/browse", output.getvalue())
                self.assertEqual(cluster.called, bool(flags))

    def test_negative_requirements_are_independent(self):
        suite = list(full_scenarios("sample"))
        steps = [step for item in suite for step in item.steps if not step.extra]
        seen = {True: {step.operation for step in steps}, False: set()}
        for label, statuses in (("denial", (401, 403)), ("invalid input", (400, 422)), ("missing record", (404,))):
            passed = [step for step in steps if step.status not in statuses]
            self.assertTrue(any(gap.startswith(label) for gap in driver.gaps(seen, passed, False)))

    def test_postgres_socket_clones_and_cleanup_on_failure(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with (
                patch.object(driver.postgres.shutil, "which", side_effect=lambda tool: tool),
                patch.object(driver.postgres.subprocess, "run") as run,
                self.assertRaisesRegex(RuntimeError, "exercise failed"),
                driver.postgres.cluster(root, driver.environment(root)) as create,
            ):
                (root / "cluster").mkdir()
                (root / "cluster/postmaster.pid").touch()
                left = create("reference", "archive")
                right = create("candidate", "archive")
                self.assertNotEqual(left, right)
                self.assertIn(f"?host={root}", left)
                raise RuntimeError("exercise failed")
            commands = [call.args[0] for call in run.call_args_list]
            self.assertIn(f"-h '' -k {root}", commands[1][commands[1].index("-o") + 1])
            for command in commands[2:4]:
                self.assertEqual(command[command.index("-T") + 1], "archive")
            self.assertEqual(commands[-1][-1], "stop")

    def test_provider_requires_valid_cookie_redirect_and_one_use_exchange(self):
        from telegram_archive.web import oidc

        mock = Provider("https://provider.invalid", "sample-secret")
        config = oidc.OIDCConfig(mock.issuer, "sample", mock.secret, REDIRECT)
        meta = {"authorization_endpoint": mock.issuer + "/authorize"}
        normalized = []
        for _ in range(2):
            state = oidc.new_login_state()
            cookie = oidc.sign_state(mock.secret, state["state"], state["nonce"], state["verifier"], EPOCH)
            location = oidc.authorize_url(meta, config, state)
            with self.assertRaisesRegex(AssertionError, "signature"):
                mock.login(location, cookie + "x")
            with self.assertRaisesRegex(AssertionError, "redirect"):
                mock.login(location + "&extra=true", cookie)
            bound, code, value = mock.login(location, cookie)
            self.assertEqual(bound, state["state"])
            normalized.append(value)
            fields = {
                "grant_type": ["authorization_code"],
                "code": [code],
                "redirect_uri": [REDIRECT],
                "code_verifier": [state["verifier"]],
            }
            auth = "Basic " + base64.b64encode(b"sample:sample-secret").decode()
            self.assertIsNone(mock.exchange(fields | {"code_verifier": ["wrong"]}, auth))
            self.assertIsNone(mock.exchange(fields, None))
            token = mock.exchange(fields, auth)["id_token"]
            oidc.validate_id_token(token, mock.issuer, config, state["nonce"], EPOCH)
            self.assertIsNone(mock.exchange(fields, auth))
        self.assertEqual(*normalized)

    def test_broken_cursor_binding(self):
        with self.assertRaisesRegex(AssertionError, "next_cursor"):
            self.capture(
                httpx.Response(200, json={"changes": [{"cursor": "one"}], "next_cursor": "two"}),
                get("/api/changes"),
            )

    def test_successful_builder_missing_fixture(self):
        output = io.StringIO()
        with (
            patch("sys.argv", ["viewer", "--self-check"]),
            redirect_stderr(output),
            redirect_stdout(output),
            patch.object(driver.subprocess, "run"),
        ):
            self.assertEqual(driver.main(), 1)
            self.assertIn("missing fixture", output.getvalue())

    def test_failed_fixture_exits_nonzero_in_smoke(self):
        output = io.StringIO()
        with (
            patch("sys.argv", ["viewer", "--self-check"]),
            redirect_stderr(output),
            redirect_stdout(output),
            patch.object(driver.subprocess, "run", side_effect=subprocess.CalledProcessError(1, "fixture")),
            patch.object(driver, "exercise") as exercise,
        ):
            self.assertEqual(driver.main(), 1)
        self.assertIn("FAIL setup", output.getvalue())
        exercise.assert_not_called()


if __name__ == "__main__":
    unittest.main()
