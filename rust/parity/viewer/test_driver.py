# SPDX-License-Identifier: GPL-3.0-or-later
"""Negative controls for the runner. No service or archive needed."""

import base64
import io
import mimetypes
import subprocess
import tempfile
import unittest
from contextlib import nullcontext, redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import patch

import httpx

from . import __main__ as driver
from . import reference
from .provider import REDIRECT, Provider
from .scenarios import CALLBACK, EPOCH, Case, Scenario, full_scenarios, get, scenarios
from .wire import Peer, compare


class DriverTests(unittest.TestCase):
    def capture(self, response, case=None):
        with patch.object(httpx.Client, "request", return_value=response):
            peer = Peer("http://127.0.0.1", b"sample")
            try:
                return peer.step(case or get("/api/health"))
            finally:
                peer.close()

    def test_reference_ignores_the_host_mime_table(self):
        # A Mac's /etc/apache2/mime.types maps .ico to image/x-icon; the 9.x
        # viewer image has no such file and answers from Python's own table.
        with tempfile.TemporaryDirectory() as home:
            host = Path(home, "mime.types")
            host.write_text("image/x-icon ico\n")
            saved = mimetypes.knownfiles
            try:
                mimetypes.knownfiles = [str(host)]
                mimetypes.init()
                self.assertEqual(mimetypes.guess_type("favicon.ico")[0], "image/x-icon")
                reference.builtin_mime_types()
                self.assertEqual(mimetypes.guess_type("favicon.ico")[0], "image/vnd.microsoft.icon")
            finally:
                mimetypes.knownfiles = saved
                mimetypes.init()

    def test_every_differing_case_is_reported(self):
        class Fixed:
            def __init__(self, answers):
                self.answers = iter(answers)

            def step(self, case):
                return next(self.answers)

        steps = [get("/api/health"), get("/api/chats"), get("/api/stats")]
        same = [{"status": 200}] * 3
        passed = []
        driver.check([Fixed(same), Fixed(same)], steps, passed)
        self.assertEqual(passed, steps)

        changed = [{"status": 200, "type": "a"}, {"status": 200}, {"status": 200, "type": "b"}]
        planted = [{"status": 200, "type": "x"}, {"status": 200}, {"status": 200, "type": "y"}]
        passed = []
        with self.assertRaises(driver.CaseFailures) as raised:
            driver.check([Fixed(changed), Fixed(planted)], steps, passed)
        self.assertEqual(passed, [steps[1]])
        self.assertEqual(
            raised.exception.differences,
            [
                "GET /api/health (200) $.type: different str values: expected 'a', actual 'x'",
                "GET /api/stats (200) $.type: different str values: expected 'b', actual 'y'",
            ],
        )
        with self.assertRaisesRegex(AssertionError, r"\$\.session: different str values: expected <hidden>"):
            compare({"session": "one"}, {"session": "two"})

    def test_a_search_hit_may_name_a_listed_account(self):
        # #996: v10 adds chat.account_id to each search hit. 9.x cannot say it,
        # so the candidate's value is expected when /api/accounts listed it.
        class Fixed:
            def __init__(self, answers):
                self.answers = iter(answers)

            def step(self, case):
                return next(self.answers)

        steps = [get("/api/accounts"), get("/api/search/messages?q=sample")]

        def answers(account=None):
            chat = {"ref": "sample-room", "title": "Team chat"}
            if account is not None:
                chat["account_id"] = account
            return [
                {"status": 200, "body": {"accounts": [{"id": 1, "label": "Account A"}]}},
                {"status": 200, "body": {"query": "sample", "results": [{"id": 1, "chat": chat}]}},
            ]

        passed = []
        driver.check([Fixed(answers()), Fixed(answers(1))], steps, passed, driver.expected_response)
        self.assertEqual(passed, steps)
        for bad in (2, True, "1"):
            with self.subTest(bad=bad), self.assertRaises(driver.CaseFailures):
                driver.check([Fixed(answers()), Fixed(answers(bad))], steps, [], driver.expected_response)

    def test_differing_cases_fail_the_run_and_are_all_listed(self):
        def finish(directory, item, *args):
            passed = args[-3]
            passed.extend(item.steps[1:])
            raise driver.CaseFailures([f"GET /first-of-{item.name} (200) $.x: planted"])

        with (
            tempfile.TemporaryDirectory() as root,
            redirect_stdout(io.StringIO()) as out,
            patch.object(driver, "prepare"),
            patch.object(driver, "exercise", side_effect=finish),
        ):
            self.assertEqual(driver.run(Path(root), Path("candidate"), False, False), 1)
        lines = out.getvalue().splitlines()
        suite = list(scenarios("x"))
        self.assertEqual(sum(line.startswith("FAIL sqlite/") for line in lines), len(suite))
        self.assertIn(f"failures={len(suite)}", lines[-2])
        self.assertTrue(all("skipped=0" in line for line in lines if " passed=" in line and "failed=1" in line))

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
            len({step.url for step in cases if step.target == "/static/{path}" and step.status == 200}), 24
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

    def test_redirect_location_compares_by_resolved_url(self):
        case = get("/api/health/", 307)
        absolute = self.capture(httpx.Response(307, headers={"location": "http://viewer.invalid/api/health"}), case)
        relative = self.capture(httpx.Response(307, headers={"location": "/api/health"}), case)
        compare(absolute, relative)

        other_path = self.capture(httpx.Response(307, headers={"location": "/api/other"}), case)
        with self.assertRaisesRegex(AssertionError, r"location"):
            compare(absolute, other_path)

        other_origin = self.capture(httpx.Response(307, headers={"location": "http://other.invalid/api/health"}), case)
        with self.assertRaisesRegex(AssertionError, r"location"):
            compare(absolute, other_origin)

        other_scheme = self.capture(
            httpx.Response(307, headers={"location": "https://viewer.invalid/api/health"}), case
        )
        with self.assertRaisesRegex(AssertionError, r"location"):
            compare(absolute, other_scheme)

    def test_relative_redirect_uses_nested_request_path(self):
        case = get("/nested/path/", 307)
        absolute = self.capture(
            httpx.Response(307, headers={"location": "http://viewer.invalid/nested/path/next"}), case
        )
        relative = self.capture(httpx.Response(307, headers={"location": "next"}), case)
        compare(absolute, relative)

    def test_push_subscription_keys_decode_to_p256_and_auth(self):
        push = next(item for item in full_scenarios("sample") if item.name == "push")
        subscribe = next(
            step for step in push.steps if step.operation == ("POST", "/api/push/subscribe") and step.status == 200
        )
        keys = subscribe.body["keys"]
        p256dh = base64.urlsafe_b64decode(keys["p256dh"] + "=" * (-len(keys["p256dh"]) % 4))
        auth = base64.urlsafe_b64decode(keys["auth"] + "=" * (-len(keys["auth"]) % 4))
        self.assertEqual(len(p256dh), 65)
        self.assertEqual(p256dh[0], 0x04)
        self.assertEqual(len(auth), 16)


if __name__ == "__main__":
    unittest.main()
