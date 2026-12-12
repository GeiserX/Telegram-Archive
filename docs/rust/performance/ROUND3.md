# Rust viewer performance — round 3: DISPLAY_CHAT_IDS search and stats

Date: 2026-12-09 (Asia/Shanghai)
Worktree: `/home/hsy/.local/share/opencode/worktree/95311e/rust-perf2`
Branch: `rust-perf2` (based on `cd1f5cd` from round 2).
Production was not touched: no deploy, no restart, no write to the production
archive. Private SQLite copies and private viewer ports were used.

## 1. Result

With `DISPLAY_CHAT_IDS=-1001332262318` on the 115k production copy, three-run
medians (40 warmed samples per endpoint):

| endpoint | before (round 2) | after (round 3) | change |
|---|---:|---:|---:|
| global search, 0 hits | 80.83 ms | **1.61 ms** | −98.0% |
| global search, `hello` | 84.44 ms | **2.25 ms** | −97.3% |
| global search, `the` (3,046 hits) | 126.25 ms | **14.31 ms** | −88.7% |
| global search, `the`, offset 5,000 | 76.12 ms | **12.30 ms** | −83.8% |
| `GET /api/stats` | 124.07 ms | **1.42 ms** | −98.9% |
| search, 4 workers p50 | 523.26 ms | **26.84 ms** | −94.9% |
| search, 4 workers p95 | 601.06 ms | **40.31 ms** | −93.3% |
| stats, 4 workers p50 | 339.32 ms | **4.62 ms** | −98.6% |

Unrestricted 8091-equivalent behaviour does not regress:

| fixture | before | after | change |
|---|---:|---:|---:|
| 115k 0-hit | 1.63 ms | 1.63 ms | 0.0% |
| 115k `the` | 11.82 ms | 11.44 ms | −3.2% |
| 210k `benchmark` (21k hits) | 81.46 ms | 79.16 ms | −2.8% |
| 210k `benchmark`, offset 5,000 | 86.40 ms | 86.88 ms | +0.5% |
| 210k `a` (dense token) | 201.43 ms | 200.07 ms | −0.7% |
| 210k stats | 1.39 ms | 1.42 ms | +2.7% |

The production numbers in the brief (0-hit ~70 ms, stats ~119 ms) were
reproduced locally on the same fixture and environment: round-2 binary with
`DISPLAY_CHAT_IDS` gave 80.83 ms / 124.07 ms p50. The staging containers
8090–8092 were not visible from this session (`docker ps` has only unrelated
containers), so the same environment variables and DB copy were used on private
ports 8951–8961. The orchestrator should repeat the two reference requests on
8092/8091 after deploying the new image.

## 2. Root cause

### 2.1 Restricted search flipped SQLite's join order

`UserContext::scope()` turns `DISPLAY_CHAT_IDS` into `ChatScope::ids`.
`global_search_side_sqls` added that scope predicate to the side query:

```sql
SELECT m.account_id, ..., 0 AS via_transcript
FROM messages m
JOIN chats c ON c.account_id = m.account_id AND c.id = m.chat_id
WHERE 1=1 AND c.id IN (?) AND <fold guard> AND
      m.rowid IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?)
```

With the extra `c.id IN (...)`, SQLite stopped driving from the FTS virtual
table. The 0-hit plan became:

```
SEARCH m USING INDEX idx_messages_topic (chat_id=?)
  LIST SUBQUERY 5
    SCAN messages_fts VIRTUAL TABLE INDEX 0:M1
...
```

That tests the FTS subquery for every message in the visible chat: 115,220
checks for a 0-hit search, ~80 ms. The transcript side flipped similarly to
`SEARCH media USING INDEX idx_media_downloaded (chat_id=?)`, scanning the 21k
media rows even though `media_transcripts` was empty.

The fix pins the virtual tables as the outer loop, exactly like the in-chat
search does:

```
FROM (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?) AS f
CROSS JOIN messages m
JOIN chats c ON ...
WHERE m.rowid = f.rowid AND c.id IN (...) AND <fold guard>
```

New plan (restricted, 0 hits):

```
MATERIALIZE foldable
SCAN messages_fts VIRTUAL TABLE INDEX 0:M1
SEARCH m USING INTEGER PRIMARY KEY (rowid=?)
SEARCH c USING INDEX sqlite_autoindex_chats_1 (account_id=? AND id=?)
SCAN foldable
...
```

For the transcript side the outer loop is `media_transcripts_fts`; an empty
transcript index never touches `media`.

Unrestricted search keeps the original plan. The FTS-outer shape is fastest
for the restricted/no-hit case, but the original plan is already optimal for a
dense archive-wide hit set; conditioning on an actual scope predicate avoids a
+23% regression at 210k offset 5,000 (86.40 → 106.11 ms when always pinned).

### 2.2 Restricted stats scanned every downloaded media row

`/api/stats` for a restricted viewer ran `visible_media_bytes`:

```sql
SELECT account_id, chat_id, content_hash, file_name, COALESCE(file_size, 0)
FROM media WHERE downloaded = 1 AND chat_id IN (?)
```

The 115k copy has 16,944 downloaded rows. SQLx logged **50.4 ms** for the
statement; mapping 16k rows to JSON and rebuilding the
`(content_hash, file_name)` dedup map took the rest of the ~120 ms. The
metadata + visible-pair queries were ~1 ms each.

The live distinct-byte calculation itself is only needed to avoid counting a
blob twice when the same file is reposted across chats. `/api/stats` already
serves chats/messages/media counts from the hourly `cached_stats` snapshot and
returns `stats_calculated_at`; only this byte total was still recomputed live
on every request.

## 3. Changes

Only `src/web/public.rs`, `src/web/state.rs` and `src/web/mod.rs` changed.

### Search

- SQLite restricted scope (`ids`, `accounts` or `refs` present) uses
  `CROSS JOIN` FTS virtual tables on both sides, mirroring
  `chat_search_side_sqls`. Bind order is FTS first, then scope/fold.
- Unrestricted SQLite and PostgreSQL keep the original indexed predicate.

### Stats

- Added `StatsMediaCache` in `AppState`: a bounded in-memory memo of exact
  distinct media bytes keyed by **`stats_calculated_at`** plus the sorted
  `(account_id, chat_id)` pair set. It is not an independent TTL cache.
  - `stats_calculated_at` changes (scheduler or `/api/stats/refresh`) → the
    entry for the old snapshot is refused and cleared on next use.
  - a pair set not stored for the current snapshot → one exact live
    aggregation; the result is memoised for the same snapshot.
  - no timestamp → always live exact aggregation.
  - at most 64 pair sets are retained; memory is 64 × (pairs + i64).
- The display-chat set is prewarmed at viewer startup and rechecked every 30 s
  by `stats_cache_warmer`, so the first request after a viewer restart or a
  stats snapshot change normally hits the memo.
- `visible_media_bytes_for_db` is the shared exact calculation used by both
  the request path and the memo. No per-chat media sums are substituted: the
  returned `total_size_mb` remains byte-for-byte the same as the old live
  calculation for the same snapshot.

No schema, Alembic, pool/cache size, media route, backup, scheduler refresh
code, frontend, or HTTP/JSON shape changed.

## 4. Correctness and contract checks

- JSON byte equality against the pre-round-3 (round-2) binary:
  - unrestricted 115k, 210k single-account, 210k two-account: 27 cases each;
  - `DISPLAY_CHAT_IDS` restricted 115k, 210k single-account, 210k
    two-account: 27 cases each;
  - restricted `allowed_accounts=[1]`, `allowed_chat_refs=[the production
    chat ref]`, and `no_download` viewers with `DISPLAY_CHAT_IDS`: 6 cases each
    on 115k and two-account fixtures.
  - Cases include `hello`, `the`, `benchmark`, `a`, `covid-19`, `foo_bar`,
    `中文`, punctuation/emoji, quotes/`%`/`_`/backslash, limit 1/100,
    omitted limit, offset 0/50/5000, invalid limit/offset (422), empty/missing
    query (422), over-long query (422), and `/api/stats`.
- Stats invalidation check: with `DISPLAY_CHAT_IDS`, one downloaded media row
  was increased by 1 MiB and `stats_calculated_at` was advanced (simulating a
  refresh). The first request recomputed `total_size_mb` (+1.00 MiB,
  150.94 ms); the next request returned the same value from the new snapshot
  in **1.83 ms**. A request for the old snapshot can no longer hit the memo.
- A restricted `allowed_accounts=[1]` viewer plus `DISPLAY_CHAT_IDS` had
  `/api/stats` p50 **1.45 ms** over 20 warmed requests (same pair set).
- `cargo fmt --check`: pass.
- `cargo clippy --all-targets -- -D warnings`: pass.
- `cargo test --lib`: **125 passed** (123 old tests + stats-cache snapshot test
  + restricted/unrestricted SQL-shape test; no test removed).
- HTTP replay: **35/37**, exactly the two known fixture-drift cases
  (`10-api-status` `$.database.size_bytes`, `18-api-admin-audit` `$.logs`
  length). No new differences.
- Browser smoke: **10/10 OK**.

## 5. Risks and what was not done

- `total_size_mb` for restricted viewers is now **snapshot-consistent** with
  the rest of `/api/stats`: it is computed once per `stats_calculated_at` and
  reused until that timestamp changes. Before this round it was live on every
  request while chats/messages/media counts already came from the same hourly
  snapshot. If media changes between hourly refreshes, the byte total follows
  the snapshot and the response's `stats_calculated_at` says so; it is never
  served under a newer timestamp. A first request for an uncached pair set
  after a refresh still pays one exact aggregation (about 120 ms on this
  archive), then memoises it for that snapshot.
- The stats memo has no cross-snapshot expiry: matching only on
  `stats_calculated_at` is deliberate. A manually edited `cached_stats` with an
  unchanged timestamp is out of contract.
- Restricted 210k with a single visible chat and a dense query is the one
  shape where FTS-outer is slower than the old chat-index scan: offset 5,000
  was 42.14 ms before and 81.55 ms after in a one-run probe
  (`DISPLAY_CHAT_IDS=1000000`). Correctness/JSON are unchanged, and the
  production 115k restricted path improves by 83–98%. A density-aware two-plan
  choice was not added because it needs an extra FTS count probe on every
  restricted request, which would add fixed cost to the 0-hit target.
- PostgreSQL was not benchmarked. The stats memo is backend-neutral; the
  restricted FTS-outer branch is SQLite-only and PostgreSQL keeps its old
  predicate, so no PG plan was changed.
- Staging 8090–8092 were not reachable from this session. Local reproduction
  used the same env (`DB_TYPE=sqlite`, `DISPLAY_CHAT_IDS`,
  `SHOW_STATS=true`, `PUSH_NOTIFICATIONS=basic`, `VIEWER_TIMEZONE=Asia/Shanghai`)
  on private copies/ports. The orchestrator should re-run the two reference
  requests on 8092 (restricted) and 8091 (unrestricted) after deploying.
- Not done: incremental media-byte accounting, a density-aware search plan,
  any pool/cache-size change, any schema/backup/media/frontend change.

## 6. Merge

Branch `rust-perf2` contains one commit on top of the round-2 commit:

```
src/web/public.rs
src/web/state.rs
src/web/mod.rs
docs/rust/performance/ROUND3.md
```

`rust-only-v1` is intentionally not advanced. After review/merge on the
orchestrator side, run the usual gates and then measure the production viewer
with the real `DISPLAY_CHAT_IDS`; the expected fixed-cost change is FTS-outer
for restricted search and no media scan per restricted stats request.
