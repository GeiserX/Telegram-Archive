# SPDX-License-Identifier: GPL-3.0-or-later
"""Negative controls for the runner. No service or archive needed."""

import io
import subprocess
import unittest
from contextlib import redirect_stderr, redirect_stdout
from unittest.mock import patch

import httpx

from . import __main__ as driver
from .scenarios import CALLBACK, Case, Scenario, get, scenarios
from .wire import Peer, compare


class DriverTests(unittest.TestCase):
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

    def test_strict_rejects_passing_partial_matrix(self):
        def finish(root, scenario, suite, candidate, password, key, seen, passed, verbose):
            seen[scenario.callback] = {case.operation for case in scenario.steps if not case.extra}
            passed.extend(scenario.steps)

        for flags, status in [([], 0), (["--full"], 1)]:
            output = io.StringIO()
            with (
                self.subTest(flags=flags),
                patch("sys.argv", ["viewer", "--binary", __file__, *flags]),
                redirect_stdout(output),
                patch.object(driver, "prepare"),
                patch.object(driver, "exercise", side_effect=finish),
            ):
                self.assertEqual(driver.main(), status)
                self.assertIn("postgresql", output.getvalue())
                self.assertIn("legacy/browse", output.getvalue())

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
