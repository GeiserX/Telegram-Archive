# Rust 备份下载吞吐 2.7× 差距：证据、修复与 A/B

- 分支：`backup-speed`（基于 `rust-only-v1@d2d5848`）
- 生产：`rust13`，只读检查（日志/DB/env/容器网络计数）；未部署、未重启、未 push
- 代码：`src/telegram/connection.rs`、`src/telegram/parallel.rs`、`src/telegram/media.rs`
- 结论：**主因是 Rust 把 N 个 `upload.getFile` 复用在 1 条 TCP 上；Python 的
  `PARALLEL_DOWNLOAD_CONNECTIONS=2` 是 2 条独立 MTProto/TCP sender。**
  当前 Rust 生产配置是 2 个“并发 chunk”，但仍然只有 1 条 TCP。

## 1. 量化对比

### 1.1 生产实际配置（`.env`，只读）

| 变量 | 值 |
| --- | --- |
| `DOWNLOAD_MEDIA` | `true` |
| `MAX_MEDIA_SIZE_MB` | `0`（不限） |
| `PARALLEL_DOWNLOAD_ENABLED` | `true` |
| `PARALLEL_DOWNLOAD_MIN_SIZE_MB` | `20` |
| `PARALLEL_DOWNLOAD_CONNECTIONS` | **`2`** |
| `PARALLEL_DOWNLOAD_PART_SIZE_KB` | `512` |
| `MEDIA_FLOOD_SLEEP_THRESHOLD` | `60` |
| `MAX_FLOOD_RETRIES` / `MAX_FLOOD_WAIT_SECONDS` | `5` / `3600` |
| `CHECKPOINT_INTERVAL` / `BATCH_SIZE` | `1` / `100` |
| 代理 | `socks5://192.168.31.10:7891` |

`.env.bak.20261117-*` 显示 2026-11-17 10:21 起就是 `ENABLED=true`、
`CONNECTIONS=2`；`.env` 的 mtime 也是 2026-11-18。**Python 生产期同样是 2 条
sender，不是 4。** 这排除了“Python 用了 4 条、Rust 只用了 2 条”的猜测；差距是
2 条真实 TCP vs 1 条真实 TCP。

### 1.2 Python 每日下载量（来源：生产 DB `download_date`）

生产 DB `/data2/telegram-archive-data/backups/telegram_backup.db` 的
`media.download_date` 按日统计（只读 SQL）：

| 日期 | 文件数 | 字节 | 约 GB/天 |
| --- | ---: | ---: | ---: |
| 11-18 … 12-07（20 个完整日） | — | — | **均值 117.5， 中位 115.0** |
| 11-22 | 847 | 141,982,690,107 | 142.0 |
| 11-30 | 948 | 179,427,251,867 | 179.4 |
| 12-01 | 1278 | 212,050,179,951 | 212.1 |
| 12-04 | 843 | 152,300,859,459 | 152.3 |
| 12-07 | 587 | 104,061,517,499 | 104.1 |

用户口径 **137 GB/天** 落在 Python 的实际日分布内（高日 142–212 GB），并非
测量错误；20 日均值 117.5 GB/天 ≈ **1.36 MB/s**，137 GB/天 ≈ **1.59 MB/s**。

### 1.3 Rust 每日下载量（同一 DB 口径）

| 日期 | 文件数 | 字节 | 约 GB/天 | 备注 |
| --- | ---: | ---: | ---: | --- |
| 12-08（10:00 UTC 后） | 354 | 72,083,371,671 | 72.1（14h） | rust3–rust7 早期版本 |
| 12-09 | 260 | 44,738,610,025 | **44.7** | rust12 前后，对应“约 50GB/天” |
| 12-10（本次 rust13，11:17–17:22） | 31 | 3,936,266,976 | 3.9（6h） | 本轮恰逢代理抖动 |
| 12-10 容器 RX（11:17–17:29） | — | 4,071,307,910 | 0.18 MB/s 均值 | 含重试/刷新重复字节 |

12-09 的 44.7 GB/天 = **0.517 MB/s**，与用户口径 50 GB/天（0.59 MB/s）一致。
本轮 rust13 的 0.15–0.36 MB/s 更低，原因是 17:24 起代理出现连续
`read 0 bytes`（555 条），以及一个大文件反复刷新；不是修复前的稳定基线。

### 1.4 近期 24h 日志统计（`docker logs telegram-backup`）

| 指标 | 数值 |
| --- | ---: |
| 容器运行 | 2026-12-10 11:17:19 起（约 6h12m） |
| `FLOOD_PREMIUM_WAIT` | **2571 次** |
| FloodWait 秒数合计（按日志 value） | **32,661 s** |
| value 分布 | 12/13/14 秒占绝大多数（11: 297，12: 683，13: 717，14: 375，15: 356） |
| 节奏 | 约每 16 s 两条（两个在途请求各一条），13 s 睡眠 + ~3 s 请求 |
| `FILE_REFERENCE_EXPIRED` | 18 次，全部刷新成功；`.part` 保留并续传 |
| `read 0 bytes` | 555 次（17:24 后集中出现，代理/网络故障） |
| `Batch checkpoint` | 25 次，媒体字节合计 **3,218,643,415**（3.22 GB / 6h ≈ 0.147 MB/s） |
| 最后 21 分钟（17:01→17:22） | 453 MB / 21min ≈ **0.36 MB/s** |

`FLOOD_PREMIUM_WAIT` 是 Telegram 对非 Premium 账号的正常下载限速，不是错误；
问题在于 Rust 只有 1 条 TCP 承担全部限速窗口。

### 1.5 串行/相册/part 证据

- 媒体目录中同一时刻只有 1 个 `.part` 在增长（本次为 239→245 MB 的
  `6271408067619849326_…mp4.part`，mtime 每秒变化）；其余 `.part` 是历史残留。
- `Batch checkpoint` 的 `AlbumBoundary` 只提交消息批次，不是并行下载；Python
  和 Rust 都是**串行处理媒体**。
- `FILE_REFERENCE_EXPIRED` 刷新后从 `.part` 的已对齐前缀续传（媒体码
  `media.rs` 的 `plan_part` / `resume_plan`），不会制造 gap；日志里的
  “retrying from byte 0” 是 part 本身为 0 的新文件，不是刷新丢 offset。

## 2. 代码级差异表

| 维度 | Python 生产（参考实现） | 修复前 Rust | 是否解释 2.7× |
| --- | --- | --- | --- |
| 每个大文件的 TCP 连接 | `ParallelDownloader._build_senders` 创建 `connections` 个独立 `MTProtoSender`；生产 `CONNECTIONS=2` → 2 条 | `parallel.rs` 在同一个 `Client`/`SenderPool` 上并发 N 个 `iter_download`；grammers `SenderPool` 每个 DC 只 `find` 一条连接，没有就建一条，之后所有请求都进同一条 `sender` 队列 → **1 条** | **主因** |
| 每条连接的请求数 | 每个 worker 循环一次一个 `upload.getFile` | 同一条 TCP 上最多 N 个请求在途 | 放大主因 |
| sender 生命周期 | 每个文件建 sender、结束时关闭；DC auth key 缓存 | 一条共享连接贯穿整轮 | 不是差异 |
| chunk / part | 512 KiB，min 20 MB（生产 env） | 512 KiB，min 20 MB | 否 |
| 媒体并发 | 串行，一个文件完成再下一个（相册也只是批次边界） | 同样串行 | 否 |
| Flood 吸收 | Telethon `_call` 按 `CONSTRUCTOR_ID` 记录 `_flood_waited_requests`，<=`flood_sleep_threshold`(60) 睡眠后**重发同一请求**；ParallelDownloader 的 worker 也走 `_call` | grammers `AutoSleep` 每个请求 `tries=1`、threshold 60，睡眠后重发同一请求；外层 `media.rs` 只处理漏出的 flood，<=60 时 Absorb 并从 `written` 重建窗口 | 否（机制相近；Rust 的 1 次重试更少，属次要） |
| 单流请求大小 | `download_media` 按大小 128/256/512 KiB | 固定 512 KiB | 次要 |
| 文件引用过期 | Telethon `_iter_download` 内 `msg_data` 可原地刷新并续传 | 外层 refresh + `.part` 对齐续传（已验证） | 否（不是 offset 丢失） |
| 代理 | 同一 `socks5://192.168.31.10:7891` | 同一代理 | 否（但代理的**单 TCP 限速**会放大 TCP 数差异） |

### 2.1 grammers 源码证据

`grammers-mtsender-0.12.0/src/sender_pool.rs`：

- `process_request` 先 `self.connections.iter().find(|connection| connection.dc_id == dc_id)`；
  只有找不到才 `create_connection`。同 DC 的后续请求全部 `rpc_tx.send` 到同一条
  `run_sender`。
- `SenderPoolHandle` 的公开 API 没有 `add_connection`/`connect_more`。
- 因此 `PARALLEL_DOWNLOAD_CONNECTIONS=2` 在修复前只是“同一条 TCP 上 2 个在途
  请求”，不是 2 条 TCP。T2 的 `tmp/t2/research.md` 也记录过这个限制，并明确把
  “真正的多条 TCP”留给后续。

### 2.2 Python 源码证据

`telegram_archive/parallel_download.py`：

- `_worker` 每个 sender 一次只发一个 `GetFileRequest`；
- `_build_senders` 对 home DC 或 `FileMigrate` 后的 DC 连接 `n` 个独立
  `MTProtoSender`（`_connect_many`），全部共享同一 auth key；
- `config.py:811`：`PARALLEL_DOWNLOAD_CONNECTIONS` 默认 4，clamp 2..8；
  生产 `.env` 是 2。

### 2.3 为什么是 2.3–2.7×，而不是精确 2×

- Python 2 条 TCP 的实测均值 1.36 MB/s（117.5 GB/天），Rust 1 条 TCP 44.7
  GB/天（0.52 MB/s）→ 2.6×；用户口径 137/50 = 2.74×。
- 每条 TCP 的实际吞吐受代理、RTT、Flood 窗口影响，不是严格相等的 1 倍；
  2 条真实 TCP 的合计吞吐可以高于 2× 单条（请求/限速窗口重叠更多），也可以
  低于 2×（代理总带宽/账号限速封顶）。
- 所以正确结论是“连接拓扑差 2 条 vs 1 条”，不是“Rust 算错了 2.7 倍”。

## 3. 修复

### 3.1 真实多 sender（`src/telegram/connection.rs`）

新增 `DownloadPool`：

- `TelegramConnection::download_pool(cfg)` 按 `PARALLEL_DOWNLOAD_CONNECTIONS`
  创建 **N 个独立 `SenderPool`**，每个 pool 自己一条 TCP、一个 `Client`；
- N 个 pool 共享同一个 `Arc<JsonSession>`（`JsonSession` 内部 `Mutex`，
  `set_dc_option` 串行写，安全）；控制/刷新仍走主 `Client`，下载只走 N 个
  worker，互不抢 flood 睡眠；
- `PARALLEL_DOWNLOAD_ENABLED=false` 时创建 0 个，保持旧的单流路径；
- `Drop` 对每个额外 pool `quit()` + `abort()`，不会泄漏连接；
- 每个 pool 的 `updates` receiver 被丢弃，`run_sender` 只标记
  `updates_closed`，不影响请求。

### 3.2 一个 sender 一个请求（`src/telegram/parallel.rs`）

- `worker_index(offset, part_size, workers) = (offset/part_size) % workers`；
  chunk 静态分配给 worker；
- 调度预算仍为 `window + pending < connections`，前瞻窗口
  `written + connections * part_size`；由于 chunk 偏移连续且窗口长度等于
  worker 数，任意窗口内每个 worker 最多 1 个在途请求；
- 失败/取消兄弟请求、顺序写 `.part`、coverage 校验、`part` 续传语义全部不变；
- 额外 sender 出现死连接/未知 DC/transport 错误时返回
  `TransferFailure::Unavailable`，该文件自动回退单流（Python
  `ParallelDownloadUnavailable` 的等价行为），不会把一次坏 sender 变成永久失败。

### 3.3 配置/日志

- env 语义不变：`PARALLEL_DOWNLOAD_CONNECTIONS` 现在表示**真实 sender/TCP 数**，
  clamp 2..8；默认仍是 4，生产仍是 2；
- `PARALLEL_DOWNLOAD_PART_SIZE_KB` 仍 512，`MIN_SIZE_MB` 仍 20；
- 启动日志改为 `N independent sender connection(s), one request per connection`；
- 无 schema、无 DB 迁移、无 web 路由变化。

### 3.4 没改什么

- 不增加跨媒体并发（album 仍串行）；
- 不动 `MEDIA_FLOOD_SLEEP_THRESHOLD`/`MAX_FLOOD_RETRIES`；
- 不删除/重建 `.part`，不改变 `download_attempts` 计数；
- 不动容量 guard、checkpoint、pending drain、文件引用刷新。

## 4. 验证

### 4.1 不依赖 Telegram 的调度/预算基准

新增纯单元测试（`cargo test --lib`）：

| 测试 | 验证点 |
| --- | --- |
| `first_window_maps_each_chunk_to_a_distinct_real_sender` | N=2..8 时第一个窗口的 N 个 chunk 恰好落到 N 个不同 worker |
| `synthetic_run_never_puts_two_chunks_on_one_sender` | 40 chunk 的确定性调度模拟：慢首块 + 乱序完成，每次调度都断言同一 sender 上最多 1 个 chunk，最终完整覆盖 |
| `worker_index_is_stable_for_partial_last_chunk_and_zero_guards` | 续传 offset / 末尾非整 chunk / 0 边界 |
| `scheduling_budget_caps_in_flight_plus_buffered_chunks` | `window+pending < N` 与前瞻窗口，慢首块最多 N-1 个 pending |
| `dead_sender_falls_back_instead_of_masking_a_refresh_error` | 死 sender → `Unavailable`；包裹的 refresh RPC 不被误判 |
| `download_pool_uses_one_real_sender_per_configured_connection` | disabled→0，enabled→2..8，clamp |
| 原有 `coverage_rejects_gaps_overlaps_and_short_files`、`failure_truncates_part_back_to_the_completed_prefix` | 无 gap / 失败回到已完成前缀 |

结果：**163 passed**（基线 158，+5；无下降）。

```text
cargo fmt --all --check                     # pass
cargo clippy --all-targets -- -D warnings   # pass
cargo test --lib                            # 163 passed
```

### 4.2 生产测量口径（用于后续部署 A/B）

```bash
# 每个 checkpoint 的完成媒体字节（替代“网卡流量”受重试影响的偏差）
docker logs --since 6h telegram-backup 2>&1 \
  | grep 'Batch checkpoint' \
  | sed -E 's/.*checkpoint: [0-9]+ message\(s\), ([0-9]+) media byte.*/\1/' \
  | awk '{s+=$1} END {printf "%.3f GB\n", s/1073741824}'

# 容器真实接收字节（包含重试/重复请求）
docker exec telegram-backup cat /proc/net/dev | awk '/eth0/ {print $2}'

# Flood 次数与秒数
docker logs --since 6h telegram-backup 2>&1 \
  | grep -c FLOOD_PREMIUM_WAIT

# 当前活动 part
find /data2/telegram-archive-data/backups/media -name '*.part' \
  -printf '%s %T@ %p\n' | sort -rn | head
```

### 4.3 预期 before/after（需生产 A/B 确认）

| 场景 | 连接 | 预期吞吐 | 预期日量 |
| --- | --- | --- | --- |
| 修复前 rust13 | 1 TCP（2 chunk 复用在同一 TCP） | 0.52–0.59 MB/s | 44.7–50 GB/天 |
| 修复后，`CONNECTIONS=2` | 2 TCP，每 TCP 1 请求 | 1.0–1.4 MB/s（按 Python 2 条实测 1.36） | **90–120 GB/天** |
| 修复后，`CONNECTIONS=4` | 4 TCP | 仅当代理/账号未封顶时接近 2× | 200+ GB/天（未保证） |

**不承诺 137 GB/天**：若 A/B 中 2→4 条不 scaling，瓶颈就是代理/账号
Flood 预算，而不是代码；此时应停在 2，不要为数字加连接。

## 5. 风险与回滚

| 风险 | 处理 |
| --- | --- |
| 多 TCP 触发 `BadStatus 429`（连接过多） | clamp 2..8，最多 8 个下载 sender + 1 个控制连接 = 9；生产保持 2 做 A/B |
| 额外 pool 的 session 写竞争 | `JsonSession` 内部 `Mutex`；所有 pool 共享同一个 `Arc`，写串行 |
| 某条 sender 死连接 | `Unavailable` → 该文件回退单流；不丢 `.part`、不增加 attempt |
| Flood 预算被拆散 | 仍只有 grammers `AutoSleep` + `media.rs` 一个外层 `flood_decision`；没有第二套 backoff |
| 连接泄漏 | `DownloadPool::Drop` quit+abort；进程退出/`connection.close()` 时回收 |
| 回滚 | 设 `PARALLEL_DOWNLOAD_ENABLED=false` 即回单流；或回滚到 `rust13` 镜像，无 DB/schema 依赖 |
| 旧 `.part` | 不变；新路径仍从已对齐前缀续传，coverage 校验不变 |

## 6. 生产部署建议（本轮未执行）

1. 构建新 immutable tag（示例 `telegram-archive-rust:9.13.0-rust15`），不要覆盖
   `rust13`；`Dockerfile.rust` 不变。
2. 保持生产 `.env` 不变：`PARALLEL_DOWNLOAD_ENABLED=true`、
   `CONNECTIONS=2`、`PART_SIZE_KB=512`、`MIN_SIZE_MB=20`，flood 阈值不动。
3. 先 `docker compose stop telegram-backup`，再
   `docker compose run --rm telegram-backup backup` 跑一轮人工观测；确认启动日志
   出现 `2 independent sender connection(s)`，再 `docker compose up -d` 交给 scheduler。
4. 观察至少一个 6 h 窗口：`Batch checkpoint` GB/h、`FLOOD_PREMIUM_WAIT`/h、
   `/proc/net/dev` RX；若 2 条连接稳定在 90–120 GB/天，再考虑 A/B 4 条。
5. 回滚：`docker compose` 镜像 tag 回到 `rust13`；或只改
   `PARALLEL_DOWNLOAD_ENABLED=false` 回到单流。无 DB/schema 迁移，`.part` 可被
   两个版本互相续传。

## 7. 生产 A/B 计划（不改风控阈值）

前置：只跑一个 backup 进程；停 scheduler 后手工跑一轮，观察 CPU/代理/Flood；
每轮至少 1 个完整调度窗口（建议 6 h）或直到完成 ≥2 GB；不要同时跑 Python/Rust。

### A/B 0：单流对照（证明问题不是“并行越大越好”）

```bash
cd /data/dockge/stacks/telegram-archive
docker compose stop telegram-backup
# .env: PARALLEL_DOWNLOAD_ENABLED=false
docker compose run --rm telegram-backup backup
docker compose up -d telegram-backup
```

记录 checkpoint 字节/6h、容器 RX、Flood 次数。预期 ~0.5 MB/s、与修复前 1 TCP
同级；如果单流反而更快，说明当前 2 chunk/1 TCP 的突发在触发限速，应优先保持
单流并只做“2 条真实 TCP”的对照。

### A/B 1：连接数（主实验）

```bash
# 固定 PARALLEL_DOWNLOAD_ENABLED=true, PART_SIZE_KB=512, MIN_SIZE_MB=20
# 第一轮：CONNECTIONS=2
docker compose stop telegram-backup
docker compose run --rm telegram-backup backup
docker compose up -d telegram-backup
# 第二轮：CONNECTIONS=4（只改这一项）
```

判定：每轮用 4.2 的三个口径记录；比较 `checkpoint GB/h` 和
`FLOOD_PREMIUM_WAIT/小时`。**若 4 条的 GB/h 不比 2 条高 30% 以上，保持 2**。

### A/B 2：part size（次要）

```bash
# 保持 CONNECTIONS=2，PART_SIZE_KB 从 512 改 256 跑一轮
```

判定：512 vs 256 的 GB/h 差异 <10% 就保持 512（更少请求、更少 flood）。

### 观测与止损

- 每 15 min 记录一次活动 `.part` 大小；10 min 不增长且 `read 0 bytes` 连续出现，
  先修代理，不要加连接；
- `FLOOD_PREMIUM_WAIT` 的 value 若持续 >60，Rust 会走 `FloodRetry`/暂停本轮，
  属于预期保护；不要为了跑满而把 `MEDIA_FLOOD_SLEEP_THRESHOLD` 调到 >60；
- 出现 `BadStatus 429` 或 `AUTH_KEY_UNREGISTERED` 增多，立刻回到
  `CONNECTIONS=2`/`ENABLED=false`；
- 任一 `.part` 出现非连续增长或 coverage 报错，停轮并保留 `.part`，不要删除。

## 8. 证据路径与时间

- 生产环境：`/data/dockge/stacks/telegram-archive/.env`（只读 grep；
  凭证未写报告）
- 生产 DB：`/data2/telegram-archive-data/backups/telegram_backup.db`（SQLite
  `mode=ro` 查询 `media.download_date/file_size`）
- 生产日志：`docker logs telegram-backup`（2026-12-10 11:17 起，`podman`
  `k8s-file`；日志输出在 stderr）
- 容器网络：`docker exec telegram-backup cat /proc/net/dev`
- 代码：`src/telegram/connection.rs`、`src/telegram/parallel.rs`、
  `src/telegram/media.rs`、`src/telegram/backup.rs`、`src/telegram/listener.rs`
- Python 参考：`/home/hsy/project/nas/telegram-archive/telegram_archive/parallel_download.py`、
  `telegram_archive/telegram_backup.py`、`telegram_archive/config.py`
- grammers 0.12：`grammers-mtsender-0.12.0/src/sender_pool.rs`、
  `grammers-client-0.12.0/src/client/files.rs`
- Telethon 1.44 `_call`/`_iter_download`：本地 wheel
  `/tmp/telethon-dl/pkg/telethon/client/{users.py,downloads.py}`
- 2026-12-10 17:24 后的 `read 0 bytes` 是代理/网络故障，单独记录，不作为代码
  基线。

## 9. 结论边界

证据支持“1 条 TCP vs 2 条 TCP”是主因；但不排除代理对单 TCP 的额外限速和
账号 Flood 预算。修复把 Rust 的传输拓扑对齐到 Python，而不是提高 flood 上限。
最终 2.7× 是否完全追平，必须由上面的 A/B 1 在生产验证；如果 2→4 不 scaling，
应如实接受代理/账号瓶颈并保持保守连接数。
