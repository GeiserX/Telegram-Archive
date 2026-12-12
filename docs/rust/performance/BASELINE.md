# Baseline — Rust viewer / backup performance

Date: 2026-12-09 (Asia/Shanghai)
Scope: local private fixtures, private ports 8940–8959, `CARGO_TARGET_DIR=tmp/target-perf`.
Production was only read (docker stats / logs / `/proc` / file sizes); no restart, no writes.

## Environment

| item | value |
|---|---|
| host CPU | Intel Xeon D-1581 @ 1.80 GHz, 28 threads (KVM) |
| NAS CPU | same model, 4 threads |
| host RAM | 62 GiB, 53 GiB available during runs |
| rustc / cargo | 1.97.1 |
| release profile | `lto = "thin"`, `codegen-units = 1`, `strip = true` (unchanged) |
| baseline binary | `tmp/perf/bin/baseline-release`, sha256 `cb8b0d10de437f067a165a6bc6ef3c521b6e9f086d42c359c3ffe3774604f6cc` |
| optimized binary | `tmp/target-perf/release/telegram-archive` |
| fixture 210k | `tmp/perf/data/bench-210k-src/backups/telegram_backup.db`, 125,632,512 B, 210,000 messages / 20 chats / 10,500 media, sha256 `1244467b…08a6e` |
| fixture prod | `tmp/perf/data/prod-115k.db`, 71,356,416 B, 115,220 messages / 1 chat / 21,405 media (16,944 downloaded), sha256 `02f08ff8…e1e6a` |
| video fixture | `tmp/t18/fixture` copied to `tmp/perf/data/video-fixture`, 187,259,530 B MP4 (`vid08.mp4`) |
| assets | `TA_ASSETS_DIR=telegram_archive/web`, index template 1,509,144 B |
| auth | `VIEWER_USERNAME=admin`, `VIEWER_PASSWORD=testpass` |

Benchmark harness: `tmp/perf/scripts/bench.py` (3+ warmups, 20 samples per endpoint,
separate process + private SQLite backup copy per run, private port). Raw JSON under
`tmp/perf/out/`. Baseline is the median of 3 runs (`baseline.json`,
`baseline-extra-1.json`, `baseline-extra-2.json`).

Profiling tools: `perf` is not installed and `perf_event_paranoid=2`; attaching
`strace -p` is denied by Yama. Attribution therefore uses `RUST_LOG=sqlx=debug`
query timings, SQLite `EXPLAIN QUERY PLAN`, in-process `perf_counter` timings,
`/proc` RSS/HWM sampling and the existing HTTP harness. Logs:
`tmp/perf/logs/{sqlx-debug,opt-sqlx-debug,final-sqlx-prod}.log`; plans:
`tmp/perf/profile/chat-search-plans.txt`, `media-lookup.txt`.

```bash
python3 tmp/perf/scripts/bench.py --scenario all \
  --binary tmp/perf/bin/baseline-release --n 20 --port-base 8956 \
  --out tmp/perf/out/baseline-extra-1.json
```

## Viewer baseline (release, 3-run median)

### 210k fixture

| endpoint | p50 ms | p95 ms | bytes |
|---|---:|---:|---:|
| `GET /api/search/messages?q=benchmark&limit=50` | 85.26 | 103.80 | 24,832 |
| `GET /api/chats/<ref>/messages?search=benchmark` | **12.57** | 13.62 | 47,367 |
| `GET /api/chats/<ref>/stats` | 8.50 | 9.77 | 231 |
| `GET /api/chats/<ref>/messages?limit=50` | 5.23 | 5.67 | 37,466 |
| `GET /api/chats?limit=50` | 5.59 | 6.85 | 14,951 |
| `GET /api/stats` | 2.26 | 2.74 | 345 |
| `GET /` | 7.18 | 9.36 | 1,509,079 |
| `GET /static/i18n/en.json` | 1.37 | 1.54 | 39,459 |
| `GET /api/health` | 1.28 | 1.41 | 38 |

Search concurrency (same global query, 40 requests per worker count):

| workers | p50 ms | p95 ms |
|---:|---:|---:|
| 1 | 83.07 | 88.08 |
| 4 | 209.42 | 246.59 |
| 8 | 394.47 | 658.25 |

Process: startup 15.98 ms; idle RSS 20.75 MB; warm RSS 59.88 MB (VmHWM 65.59 MB);
after burst 107.07 MB; 33–35 threads. Keep-alive: health 2,726 req/s, i18n 86.4 MB/s.

### Production copy (115k one-chat archive)

| endpoint | p50 ms | p95 ms | bytes |
|---|---:|---:|---:|
| global search `q=benchmark` | 1.92 | 3.31 | 119 (0 hits) |
| **chat search `search=benchmark`** | **118.44** | 125.68 | 2 (0 hits) |
| **chat stats** | **96.72** | 99.36 | 252 |
| first messages page | 6.87 | 7.44 | 50,822 |
| messages offset 500 | 5.70 | 5.97 | 35,577 |
| chats | 1.88 | 2.52 | 715 |
| stats | 2.28 | 2.62 | 442 |
| index | 7.33 | 9.65 | 1,509,079 |
| i18n | 1.39 | 1.60 | 39,459 |
| health | 1.26 | 1.37 | 38 |

Process: startup 13.67 ms; idle RSS 20.52 MB; warm RSS 41.52 MB (VmHWM 47.11 MB);
after burst 43.58 MB. Chat search and chat stats are the two user-visible outliers.

## Video Range baseline (187 MB MP4, one private copy)

| metric | value |
|---|---:|
| status / Content-Range | 206 / `bytes 0-187259529/187259530` |
| TTFB (first 64 KiB) | **19.81 ms** |
| full body | 494.95 ms |
| throughput | 378.34 MB/s |
| viewer RSS delta during 187 MB stream | **+6.02 MB** (max 24–27 MB RSS) |
| seek `bytes=93629765-94678340` | 206, exactly 1,048,576 bytes, correct `Content-Range` |
| `If-None-Match` | 304, 0 bytes |

The old media-row lookup (`entitled_media_row`) took 12.2 ms of the 19.8 ms TTFB:
the `ORDER BY downloaded DESC, id` query used `idx_media_downloaded` and scanned all
21,405 media rows in the chat. The 204 MB production “RSS 158 MB” clue is therefore
not a whole-file buffer in `gated_file`: the body already streams 64 KiB chunks and
the 187 MB run adds only ~6 MB to the process. Production `docker stats`/cgroup page
cache is the larger number.

## Backup baseline (production, read-only)

| metric | value |
|---|---:|
| container MEM / VmRSS / VmHWM | 19.76 MB / 34,972 kB / 35,848 kB |
| threads | 6 |
| CPU | 2.15 % (4 vCPU) |
| active `.part` growth | 6,291,456 B / 30 s = **0.21 MB/s** |
| local O_DIRECT 512 KiB sequential write | 965 MB/s |
| log | repeated `FLOOD_PREMIUM_WAIT ... value: 14/15` in `grammers_mtsender.sender_pool` |

The backup is Telegram/flood-bound, not CPU/disk/write-bound: one active `.part`
grew 6 MB in 30 s while CPU was 2 %; local disk can write ~965 MB/s. `.part` is a
contiguous prefix written by sequential `write_all` of 512 KiB chunks, no fsync per
chunk, and the parallel path is already enabled (2 connections).

## Python comparison (same 115k production copy, cold process)

| endpoint | Python p50 | Rust baseline p50 |
|---|---:|---:|
| chat search `search=benchmark` | 106.03 ms | 118.44 ms |
| first messages page | 41.77 ms | 6.87 ms |
| chat stats (cold) | 159.22 ms | 96.72 ms |
| chat stats (60 s in-process cache hit) | 6.6 ms | 96.72 ms (no cache) |
| global search `benchmark` | 22.98 ms | 1.92 ms |
| index | 17.76 ms | 7.33 ms |
| RSS | 111.4 MB | 41.5 MB |

Python caches chat stats for 60 s; its cold value is 159 ms. Rust intentionally
does not serve stale stats, so the fair comparison is cold-vs-cold (97 vs 159 ms).

## Noise / caveats

- Shared host: load average 2–8 during the session, with another agent's cargo
  build and viewer occasionally active. Each table uses 3–4 independent runs and
  medians; one contaminated 210k run and one video run were discarded.
- The 210k fixture's media `chat_id` values do not match its `chats` rows (synthetic
  generator quirk), so media-route work was measured on the real production/video
  fixtures instead.
- Probe ports: 8940–8959. No production service was restarted or written.
