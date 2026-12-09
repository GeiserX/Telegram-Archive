# Rust viewer performance — round 2: global search and statistics

Date: 2026-12-09 (Asia/Shanghai)
Scope: `GET /api/search/messages`, `GET /api/stats`.
Worktree: `/home/hsy/.local/share/opencode/worktree/95311e/rust-perf2`
Branch: `rust-perf2` (based on `rust-only-v1@43841ce`).
Production was not touched: no restart, no writes, no deploy. All fixtures are
private SQLite copies and all viewers used private ports 8951–8961.

## 1. Summary

| endpoint / fixture | before (3-run median p50) | after (3-run median p50) |
|---|---:|---:|
| global search, 0 hits, 115k production copy | 1.91 ms | **1.63 ms** |
| global search, `hello`, 115k production copy | 2.60 ms | **2.33 ms** |
| global search, `the` (3,046 hits), 115k | 13.69 ms | **11.82 ms** |
| global search, `the`, offset 5,000, 115k | 13.51 ms | **12.18 ms** |
| `GET /api/stats`, 115k | 2.19 ms | **1.43 ms** |
| global search, 0 hits, 210k single-account fixture | 2.01 ms | **1.72 ms** |
| global search, `benchmark` (21k hits), 210k | 80.17 ms | **81.46 ms** |
| global search, `benchmark`, offset 5,000, 210k | 95.72 ms | **86.40 ms** |
| `GET /api/stats`, 210k | 2.34 ms | **1.39 ms** |
| global search, `benchmark` (dense), 210k 2-account fixture | 96.66 ms | **92.02 ms** |
| global search, `benchmark`, offset 5,000, 2-account fixture | 112.72 ms | **97.42 ms** |
| `GET /api/stats`, 2-account fixture | 2.70 ms | **1.40 ms** |

The local warm-cache baseline is much lower than the production numbers in the
brief (0-hit 70.34 ms, `hello` 74.5 ms, stats 120.63 ms). Direct SQL against the
same copy answers a 0-hit global search in ~0.25 ms, so the production gap is
fixed per-statement cost (SQLite page reads from the archive volume plus
per-connection cache misses), not CPU work on this host. This round targets the
fixed cost directly: fewer statements and fewer serialized waves on every
request. No archive-wide cache was added, so all answers still read the current
rows.

Statement/wave count after the change:

| route | before | after |
|---|---|---|
| search, 0 hits | 4 statements, 3 serialized waves: fold probe, count+page, account owners | **2 statements, 1 wave**: count+page concurrently; no probe, no owner query |
| search, page with hits | fold probe → count+page → Stage B → owner map → one `avatar_history` query per row | count+page → (Stage B ∥ owner map) → one batched `avatar_history` query |
| `GET /api/stats` (master) | 10 point reads: cached/calculated/last_backup, account ids, 5 listener keys per account, backup flag | **1 statement**: whole tiny `metadata` table + account ids |

## 2. Profiling evidence

Environment: Intel Xeon D-1581, 28 threads, 62 GiB RAM, NVMe-local fixtures.
Production copies: `tmp/perf/data/prod-115k.db` (115,220 messages / 1 chat /
21,405 media), `tmp/perf/data/bench-210k-src/backups/telegram_backup.db`
(210,000 messages / 20 chats), `tmp/video-debug/py-search.db` (210,004
messages / 21 chats / 2 accounts, real fold duplicates). A private copy was
made per benchmark process.

### 2.1 Global search: fixed queries before the FTS work

SQLx debug on the 115k copy showed a standalone foldability probe
(`SELECT 1 FROM chats c WHERE EXISTS (... lower_copy ...)`) before the count
and page. It is cheap on this host (0.007–0.12 ms) but it is one more SQLite
round trip. For a 0-hit response the route then also fetched
`SELECT id, telegram_user_id FROM accounts ...` even though the page had no
rows, and `mask_unentitled_sender_accounts` could probe the viewer's refs for
an empty result. No count/page query scanned the whole table: SQLite drove the
FTS virtual table and looked up message rows by rowid.

Page plan before (symbolic):

```
CO-ROUTINE hits
  COMPOUND QUERY
    SEARCH m USING INTEGER PRIMARY KEY (rowid=?)
      SCAN messages_fts VIRTUAL TABLE INDEX 0:M1
      SEARCH c USING INDEX sqlite_autoindex_chats_1 (account_id=? AND id=?)
  UNION ALL
    SEARCH media_transcripts ... (empty FTS probe)
SCAN hits
  USE TEMP B-TREE FOR GROUP BY
  USE TEMP B-TREE FOR ORDER BY
```

The fold probe and the empty-page owner query were removed from the critical
path. The fold predicate is now guarded by a materialised one-row
`CROSS JOIN` (`foldable.any_fold = 0 OR <fold predicate>`), so the count and
page start immediately and archives that cannot fold do not pay the correlated
`NOT EXISTS` at runtime. Plan after (210k fixture):

```
MATERIALIZE foldable
  SCAN CONSTANT ROW
  SCALAR SUBQUERY 2
    SCAN fold_probe USING COVERING INDEX sqlite_autoindex_chats_1
SEARCH m USING INTEGER PRIMARY KEY (rowid=?)
  SCAN messages_fts VIRTUAL TABLE INDEX 0:M1
  SEARCH c USING INDEX sqlite_autoindex_chats_1 (account_id=? AND id=?)
SCAN foldable
SCAN hits
  USE TEMP B-TREE FOR GROUP BY
  USE TEMP B-TREE FOR ORDER BY
```

The guard is evaluated inside the same statement; a separate
`SELECT 1 FROM chats ...` round trip is gone. This was verified with the
2-account fixture: the fold predicate still removes the duplicate channel row,
and JSON is byte-identical.

### 2.2 Later pages paid for a count they never returned

The old route always ran `count(*)` even when `offset > 0`, where
`total`/`total_capped` are `null`. Later pages now fetch `limit + 1` keys and
answer `has_more` from the extra row. This is equivalent to the old
`offset + shown < capped_total` check for every reachable request because the
route caps `offset <= 5,000` and `limit <= 100`, so `offset + limit + 1 <= 5,101
< 10,000` (the hit cap). The 210k dense page at offset 5,000 went from
95.72 ms to 86.40 ms; the 2-account dense page went from 112.72 ms to
97.42 ms.

### 2.3 Search response: one avatar-history query per row

On the 210k fixture every chat has `avatar_photo_id = NULL`, so the old loop
ran `SELECT photo_id FROM avatar_history WHERE account_id=? AND chat_id=?
ORDER BY seen_at DESC, id DESC LIMIT 1` once per result: 50 statements for a
50-row page. They are now one statement for every distinct
`(account_id, chat_id)` pair (usually one pair per page). The `avatar_url`
path also listed the `media/avatars/{users,chats}` directory with
`read_dir` once per row and stat-ed the same files; a request-scoped
`AvatarPathCache` now lists each directory once and reuses the resolved
path. The cache is dropped when the response ends, so no cross-request stale
listing exists.

### 2.4 `GET /api/stats`: ten metadata point reads

The route read `cached_stats`, `stats_calculated_at`, `last_backup_time`,
`backup_in_progress`, `SELECT id FROM accounts`, and five listener keys per
account (active since, heartbeat, last update, deletions blocked, last rate
limit). On this host each is ~0.008 ms warm; on the production volume each is a
page read. They are now one statement:

```sql
SELECT 'metadata' AS kind, m."key" AS key, m.value AS value FROM metadata m
UNION ALL
SELECT 'account' AS kind, CAST(a.id AS TEXT) AS key, NULL AS value FROM accounts a
```

The 115k copy has 6 metadata rows and 1 account; the plan is two tiny table
scans (`SCAN m`, `SCAN a`). The returned object is assembled exactly as before;
the metadata values are the current rows on every request, not a cached
snapshot. Listeners are projected from the same map with the same
`now - 180 s` heartbeat rule. For a restricted viewer, `visible_chat_pairs` now
runs concurrently with the metadata snapshot instead of after it; the
scope-dependent media byte scan is unchanged.

## 3. Changes

Only `src/web/public.rs` changed.

- Global search:
  - Removed the serialized `fold_changes_any_hit` probe; foldability is a
    materialised one-row `CROSS JOIN` inside each side statement
    (`GLOBAL_SEARCH_FOLDABLE`, `global_search_scope_where`).
  - Count and page still run concurrently. For `offset > 0`, the count is
    skipped and `limit + 1` keys answer `has_more` (same result while
    `offset + limit + 1 <= 10,000`).
  - `account_owner_ids` is only queried when there is at least one key, and it
    runs concurrently with Stage B.
  - `avatar_seen_removed` per row is replaced by
    `avatar_seen_removed_pairs` (one window query per page).
  - Added request-scoped `AvatarPathCache` for directory listings and resolved
    avatar paths.
  - `mask_unentitled_sender_accounts` returns immediately for an empty page.
- Statistics:
  - Added `metadata_snapshot` (one statement for metadata + account ids) and
    pure `listener_states_from`.
  - `stats` uses the snapshot; `visible_chat_pairs` runs concurrently.

No schema, Alembic, pool size, cache size, media route, backup, frontend, or
HTTP/JSON contract changes. `limit`, `offset`, caps, ordering, `matched_in`,
`total`, `total_capped`, and `has_more` keep their existing semantics.

## 4. Before/after measurements

Harness: private SQLite backup copy per process, private viewer, admin login,
40 warmed samples per endpoint (20 for 4-worker runs), 3 independent runs.
Values are medians with [min–max] across the 3 run medians. Same host, same
fixtures, identical request bytes.

### 4.1 115k production copy

| endpoint | before | after | delta |
|---|---:|---:|---:|
| search 0 hits (`zzzznotfound123`) | 1.91 [1.90–1.95] | 1.63 [1.62–1.64] | −14.6% |
| search `hello` | 2.60 [2.58–2.82] | 2.33 [2.27–2.48] | −10.3% |
| search `the` (3,046 hits) | 13.69 [13.66–13.90] | 11.82 [11.44–14.24] | −13.7% |
| search `the`, offset 5,000 | 13.51 [13.40–13.59] | 12.18 [11.97–12.37] | −9.8% |
| search `hello`, limit 100 | 2.65 [2.58–2.67] | 2.34 [2.30–2.35] | −11.5% |
| search `a` (very dense token) | 31.43 [31.26–31.59] | 32.51 [32.26–32.62] | +3.4% |
| `GET /api/stats` | 2.19 [2.14–2.38] | 1.43 [1.41–1.44] | −34.6% |
| `GET /api/chats?limit=50` (control) | 1.91 [1.90–1.94] | 1.96 [1.92–1.97] | +3.0% |
| search `the`, 1 worker p50 | 14.13 [13.92–14.16] | 12.00 [11.96–12.14] | −15.1% |
| search `the`, 4 workers p50 | 25.87 [25.81–26.12] | 30.11 [28.60–30.97] | +16.4% |
| search `the`, 4 workers p95 | 50.95 | 43.84 | −13.9% |
| `stats`, 4 workers p50 | 5.11 [4.97–5.14] | 4.81 [4.69–5.04] | −5.9% |

### 4.2 210k single-account fixture

| endpoint | before | after | delta |
|---|---:|---:|---:|
| search 0 hits | 2.01 [2.00–2.04] | 1.72 [1.71–1.75] | −14.3% |
| search `hello` (0 hits) | 1.97 [1.95–2.02] | 1.67 [1.64–1.69] | −14.9% |
| search `benchmark` (21,000 hits) | 80.17 [79.98–80.26] | 81.46 [79.96–86.69] | +1.6% |
| search `benchmark`, offset 5,000 | 95.72 [95.28–95.81] | 86.40 [86.16–87.31] | −9.7% |
| search `a` (dense token) | 190.81 [190.73–192.71] | 201.43 [200.36–202.90] | +5.6% |
| `GET /api/stats` | 2.34 [2.33–2.36] | 1.39 [1.37–1.43] | −40.7% |
| search `benchmark`, 1 worker p50 | 79.90 [79.76–81.45] | 79.87 [79.73–80.06] | 0.0% |
| search `benchmark`, 4 workers p50 | 209.19 [208.82–210.53] | 212.49 [205.54–216.30] | +1.6% |
| `stats`, 4 workers p50 | 5.46 [4.94–5.46] | 4.64 [4.23–4.99] | −14.9% |

### 4.3 210k two-account fixture (real fold duplicates)

| endpoint | before | after | delta |
|---|---:|---:|---:|
| search 0 hits | 2.02 [2.00–2.05] | 1.72 [1.68–1.72] | −15.1% |
| search `benchmark` (dense, folded) | 96.66 [95.38–97.89] | 92.02 [90.39–92.80] | −4.8% |
| search `benchmark`, offset 5,000 | 112.72 [112.12–112.78] | 97.42 [96.91–97.96] | −13.6% |
| search `a` (dense token) | 243.58 [242.72–244.58] | 244.62 [241.97–247.89] | +0.4% |
| `GET /api/stats` | 2.70 [2.69–2.71] | 1.40 [1.39–1.41] | −48.2% |
| search `benchmark`, 1 worker p50 | 96.69 [95.85–98.03] | 90.83 [90.67–92.30] | −6.1% |
| search `benchmark`, 4 workers p50 | 236.99 [231.04–237.36] | 227.80 [214.16–230.76] | −3.9% |
| `stats`, 4 workers p50 | 5.41 [5.40–5.82] | 4.88 [4.64–5.06] | −9.8% |

## 5. Correctness and contract checks

- JSON byte equality against the pre-change release binary: 27 cases per
  fixture on all three fixtures (115k, 210k single-account, 210k 2-account),
  including `hello`, `the`, `benchmark`, `a`, `covid-19`, `foo_bar`, `中文`,
  punctuation-only/emoji, quotes/`%`/`_`/backslash, `limit=1/100`, omitted
  limit, `offset=0/50/5000`, invalid limit/offset (422), empty/missing query
  (422), and over-long query (422). All bodies and statuses matched exactly.
- Restricted viewers were replayed too: `allowed_accounts=[1]`,
  `allowed_chat_refs=[the production chat ref]`, and a `no_download` viewer
  (which drops the transcript side) each matched the old binary byte for byte
  on `/api/stats`, 0-hit search, `hello`, dense `the` with limit 100, and
  offset 5,000, on both the 115k and 2-account fixtures.
- Search plans were re-checked with `EXPLAIN QUERY PLAN`; the FTS virtual table
  still drives the message side by rowid, and the fold guard is materialised
  once per side statement.
- `cargo fmt --check`: pass.
- `cargo clippy --all-targets -- -D warnings`: pass.
- `cargo test --lib`: **123 passed**, same as before (no test count change).
- HTTP replay (`rust-anything app replay`, private release binary): **35/37**,
  with exactly the two known fixture-drift cases:
  `10-api-status` (`$.database.size_bytes`) and `18-api-admin-audit`
  (`$.logs` length). No new differences.
- Browser smoke (`tests/browser/smoke.mjs`, private release binary,
  `tmp/align-data/backups`): **10/10 OK**.

## 6. Risks and open items

- The production target (0-hit < 20 ms, stats < 20 ms) cannot be proven from
  this host; the local copy is already far below it. The change removes the
  fixed round trips that dominate the production numbers, but the orchestrator
  must measure on the production viewer before claiming the target. No stale
  cache is used: `stats` still reads the current metadata/account rows, and
  search still answers from the current FTS hit set.
- The 4-worker p50 on the 115k sparse hit case rose from 25.87 ms to 30.11 ms
  (+16.4%), while its p95 fell from 50.95 ms to 43.84 ms; the single-worker
  p50 improved 15%. The dense 210k 4-worker p50 is within +1.6%. If the
  orchestrator cares about that specific 4-worker p50 more than the tail, the
  fold guard can be re-examined, but the median/tail trade-off is reported as
  measured rather than hidden.
- The `q=a` token on the 210k single-account fixture went from 190.81 ms to
  201.43 ms (+5.6%); it is an extremely dense prefix query and is unchanged in
  shape apart from the fold guard. The 2-account dense token is flat (+0.4%).
- The fold guard evaluates the real correlated predicate per hit only on
  archives that can fold; the 2-account fixture confirms this is still correct.
  If a future archive grows many duplicate accounts, re-run the 2-account
  benchmark before deploying.
- PostgreSQL was not benchmarked in this round. The new SQL is portable
  (`CAST(... AS BIGINT)`, ANSI window function, `CROSS JOIN`), but only SQLite
  was exercised locally.
- Not done: merging the count and page into a single windowed statement for
  dense hits (measured slower on SQLite), changing the pool/cache (explicitly
  out of scope), and any production deploy/restart.

## 7. How to merge

Branch `rust-perf2` contains one commit on top of `rust-only-v1@43841ce`:

```
src/web/public.rs   (search + stats + avatar batching; no schema/frontend)
```

Review/merge:

```bash
git checkout rust-only-v1
git merge --ff-only rust-perf2      # or rebase the one commit
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --lib
```

After merge, run the production viewer on the archive volume and repeat the
0-hit/`hello`/`stats` request timings. The local reference medians above are
the acceptance floor; the production fixed-cost improvement should be at
least the statement-count reduction (search 0-hit 4→2 statements in one wave,
stats 10→1 statement), not a cached value.
