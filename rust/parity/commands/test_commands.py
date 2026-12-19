"""Guard coverage and ensure planted mismatches cannot pass unnoticed."""

import argparse
import io
import unittest
from contextlib import redirect_stdout
from dataclasses import replace

from telegram_archive.__main__ import create_parser

from .__main__ import Result, compare, expected_native
from .cases import COMMANDS, Case, cases


class CommandsTest(unittest.TestCase):
    def test_command_coverage(self):
        parser = create_parser()
        commands = next(a.choices for a in parser._actions if isinstance(a, argparse._SubParsersAction))
        self.assertEqual(set(commands), set(COMMANDS))
        for command, flags in COMMANDS.items():
            with self.subTest(command=command):
                args = flags.split()
                parsed = parser.parse_args([command, *args])
                self.assertEqual(parsed.command, command)
                options = {word.split("=")[0] for word in args}
                for action in commands[command]._actions:
                    if action.dest != "help":
                        self.assertTrue(options.intersection(action.option_strings), action.dest)

    def test_dispatch_boundaries(self):
        names = set()
        for case in cases():
            self.assertNotIn(case.name, names)
            names.add(case.name)
            if (
                case.args
                and case.args[0] in COMMANDS
                and case.args[0] not in {"stats", "list-chats", "status", "check-media"}
            ):
                self.assertTrue(case.code == 2 or "--help" in case.args)
            if "--repair" in case.args:
                self.assertTrue(case.code == 2 or "--help" in case.args)

    def test_migration_diagnostics_are_exact_and_local_to_the_fixture(self):
        examples = {case.name: case for case in cases()}
        original = Result(0, b"result", b"existing\n", ())
        self.assertEqual(expected_native(examples["path-short"], original), original)
        case = examples["path-long"]
        mapped = expected_native(case, original)
        self.assertEqual(
            mapped.stderr,
            b"warning: Translated DATABASE_DIR to DB_PATH. Update the name before v11.\n"
            b"warning: Translated DATABASE_PATH to DB_PATH. Update the name before v11.\nexisting\n",
        )
        with redirect_stdout(io.StringIO()):
            self.assertEqual(compare(case, mapped, original), ["stderr"])
            self.assertEqual(compare(case, mapped, replace(mapped, stderr=mapped.stderr + b"extra\n")), ["stderr"])
        with self.assertRaises(AssertionError):
            expected_native(examples["bad-config"], original)
        with self.assertRaises(AssertionError):
            expected_native(examples["help"], original)
        with self.assertRaises(AssertionError):
            expected_native(examples["root"], original)
        with self.assertRaises(AssertionError):
            expected_native(examples["data-only"], original)

    def test_planted_differences(self):
        case = Case("status", ("status", "--json"))
        expected = Result(0, b'{"healthy":true}\n', b"", ("session/",))
        with redirect_stdout(io.StringIO()):
            self.assertEqual(compare(case, expected, expected), [])
            for field, changed in [
                ("code", 1),
                ("stdout", b'{"healthy":false}\n'),
                ("stderr", b"warning"),
                ("paths", ("other/",)),
                ("stdout", b'{"healthy": true}\n'),
                ("stdout", b'{"healthy":true}'),
            ]:
                with self.subTest(field=field, changed=changed):
                    self.assertEqual(
                        compare(case, expected, replace(expected, **{field: changed})),
                        ["exit" if field == "code" else field],
                    )
