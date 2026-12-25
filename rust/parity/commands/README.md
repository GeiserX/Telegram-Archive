# Offline command comparison

Run from the checkout root with Python 3.14, the backup dependencies and a **trusted local build** of the Rust CLI. The harness never builds or downloads a candidate.

```sh
python -m unittest rust.parity.commands.test_commands
python -m rust.parity.commands --candidate rust/target/debug/telegram-archive
python -m rust.parity.commands --candidate rust/target/debug/telegram-archive \
    --case stats-cached --case list-populated --case status-healthy-json
```

Use `--help` to list the fixed case names. Each `CASE` line shows the argument vector. The driver prints unified differences, a `DIFF` line per mismatch and overlapping counts by field. Only a complete match returns zero. A reference exit outside the fixture contract, setup failure, timeout or changed executable invalidates the run. There is no expected-difference list.

## Scope

- The Python reference runs as `python -m telegram_archive`. The 16 commands receive their local options followed by help or an invalid option. Additional probes cover missing required flags, invalid choices, ambiguous prefixes and global option placement. The coverage test checks the command set and option declarations against the Python parser. These probes check observable parsing and diagnostics, without invoking the live, import, merge, export or repair handlers.
- The offline cases actually run `stats`, `list-chats`, `status` and report-only `check-media`. The Rust-only `check-health` command is compared with the Python scheduler heartbeat script. The three heartbeat cases use a fresh, stale or missing file.
- Each pair starts with independent copies at the same temporary pathname under the current directory. The Python CLI creates the empty SQLite schema. Seeded cases use synthetic SQL rows and a small media tree. Fresh cases start without a database. The status fixtures use past and future timestamps for deterministic health states. Both stale status probes use the same daily schedule set twelve hours ahead of the suite's starting UTC hour.
- The driver compares the exit code, stdout and stderr bytes including whitespace, and relative file and directory names. JSON value equality is an additional diagnostic. The driver does not compare SQLite internals or file contents. No external archive, user-supplied command arguments or inherited application settings are accepted. Stdin is closed, Python dotenv loading is disabled and native runs see an empty local `.env` and the log level is ERROR. On macOS each CLI also runs under `sandbox-exec` with networking denied. On other systems run in a network-disabled environment.
- The tests plant changes to exit status, output, diagnostics and paths, including a JSON whitespace change and a missing final newline. To exercise a real binary, put a temporary executable wrapper next to a copy named `telegram-archive` and pass the wrapper to `--candidate` with `--case stats-cached`. The unmodified build should match. This wrapper should produce `DIFF stats-cached stdout` and exit 1 from the driver.

```sh
#!/bin/sh
set -eu
dir=${0%/*}
"$dir/telegram-archive" "$@"
printf 'PLANTED MISMATCH\n'
```

## Compatibility cases

The 87 probes cover empty archives, initial directory creation, typed cached statistics, chat ordering and ISO timestamps. They compare each line of pretty-printed JSON, including the final newline. The status diagnostic for an invalid SQLite file preserves the reference text for automation. The underlying database error is classified by SQLite's numeric code. Paths and driver details are never interpolated.

Parser checks include fullwidth decimal digits, malformed API IDs, required flags, ambiguous prefixes, error ordering and help precedence. Use `--case NAME` to reproduce individual differences.


The v10 comparison expects a notice for each legacy database name in four path cases. It also pins the original invalid API ID error before expecting the v10 diagnostic with the same `Stats failed:` prefix. The root, auth and migrate help describe the native commands, and the unknown-command list adds config and viewer. Stats labels identify account and download scope, and the list table includes the account IDs from the fixture. Every other stderr byte, exit code, output byte and path must match. Missing notices and additional warnings fail the comparison.
