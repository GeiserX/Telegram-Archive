<!-- SPDX-License-Identifier: GPL-3.0-or-later -->

# Local SQLite benchmarks

Run from the repository root on Linux or macOS with Python 3.14, cached project
dependencies and a trusted, already built release executable. Use a quiet machine.
The driver requires 11 GiB free on the temporary volume at startup. It builds
nothing and never attaches to an existing service.

```sh
uv sync --offline --frozen --python 3.14 --no-install-project
uv run --offline --no-sync --python 3.14 python -m unittest rust.parity.bench.test_bench
uv run --offline --no-sync --python 3.14 python -m rust.parity.bench \
  --binary "$PWD/rust/target/release/telegram-archive-viewer" --trials 3 --rounds 50
```

Set `--binary` to the actual executable if the target directory differs. Replace
`--binary PATH` with `--python-only` for a control run. Redirect stdout to a file
outside the checkout to retain the JSON report. Progress and diagnostics go to
stderr. A failed check exits nonzero without printing a partial report.

## Workload

The driver verifies the SHA-256 of the 9.14.2
[demo generator](../../../scripts/generate_dummy_db.py) and runs it once. Its
seeded script uses noon UTC on 2026-01-15 and an empty PATH to omit optional
ffmpeg output. It creates 16 chats and 409 messages. Generated chat references,
salts and database metadata can vary across invocations. Within one invocation
every viewer gets a fresh copy of the same SQLite archive and media tree.

Each pair runs Python then Rust, one process at a time, for at least three
pairs. Each child has a temporary working directory, home and allowlisted
environment. The viewer must honor `VIEWER_HOST` (IPv4 loopback), `VIEWER_PORT`,
`DATABASE_PATH`, `BACKUP_PATH`, anonymous mode and disabled push notifications.
Use only local binaries that ignore dotenv and need no credentials. The driver
does not sandbox the executable.

Startup runs from process launch through a successful `GET /api/health` with a
connected database, retrying refused connections at 1 ms intervals. One HTTP/1.1
client then sends these GETs sequentially, once for warm-up and once per measured
round, reusing the connection when possible.

| Series | Request |
| --- | --- |
| accounts | `/api/accounts` |
| chats | `/api/chats?limit=50` |
| messages | `/api/chats/{busiest-chat-ref}/messages?limit=50` |
| search | `/api/search/messages?q=the&limit=20` |

Every request must return HTTP 200. After each round the driver checks nonempty
pages and compares the complete JSON to the first Python warm-up, ignoring object
key order. Setup, warm-up, JSON comparisons and shutdown are outside request
timing. Latency includes reading the body. Throughput divides measured requests
by the sum of measured round durations. This measures single-client reads with
warm caches. The driver neither flushes OS caches nor measures saturation.

## Optional offline replay

This mode requires the sibling parity suite in `rust/parity/backup` and a
trusted executable implementing its offline `--fixture`, `--step`, `--root`
contract. Use the replay executable only. Set `REPLAY_BIN` to its absolute path. The live backup CLI is unsuitable.

```sh
uv run --offline --no-sync --python 3.14 python -m rust.parity.bench \
  --replay --binary "$REPLAY_BIN" --trials 3
```

Both implementations consume the same synthetic `fixtures/history.json`. Each
trial starts with an empty temporary archive and restarts the process for each
checkpoint, preserving that trial's archive. Step latency includes process
startup, work and exit, with 1 ms exit polling. Total replay time sums these
durations. Throughput counts completed checkpoints per second. Outside timing
the suite compares committed rows, files, symlinks and ordered request traces
against the first Python trial at every checkpoint. This small restart workload
does not estimate sustained Telegram ingestion.

## Reading the JSON

`trials` preserves execution order. `summary` pools request latencies by route or
step across trials and summarizes other metrics across processes or replay runs.
Each distribution includes the sample count, median and nearest-rank p95.
At three samples p95 is the maximum. Increase `--trials` for startup and replay
distributions. The default viewer run measures 150 samples per route per engine.
Peak RSS uses each child's lifetime high-water mark from `wait4`, converted to
bytes. For replay it is the largest checkpoint peak in the trial. The report
includes the executable digest, fixture information and runtime versions.
