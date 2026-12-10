# Rust 备份下载吞吐 2.7× 差距：证据、修复与 A/B

- 分支：`backup-speed`（基于 `rust-only-v1@d2d5848`）
- 生产：`rust15`（多 sender 修复已部署）；本报告初版于 2026-12-10，
  **同日完成 2 vs 4 生产 A/B 与 Python/Rust 同账号受控测试后已修订**
- 范围：只读日志/DB/env；受控测试使用私有 session/DB/媒体副本；生产 backup
  暂停约 53 分钟（2026-12-10 10:52–11:45 UTC）后已恢复，`.env` 仍是 2 连接；
  未 push、未改生产 DB
- 代码：`src/telegram/connection.rs`、`src/telegram/parallel.rs`、`src/telegram/media.rs`
- 代码提交：`c33a331`（多 TCP `DownloadPool`，已部署为 rust15；A/B 后仍保留）
- A/B 结果：`docs/rust/backup-speed/ab-results.json`

## 0. 结论（A/B 之后）

1. **初版“1 条 TCP vs 2 条 TCP”假设已被生产 A/B 推翻为当前主因**：
   rust15 的 2 连接与 4 连接在 10 分钟内都是 **0.187 MB/s**（均约 112 MB），
   FloodWait 68 → 121 次。连接翻倍只让 flood 次数翻倍，字节不变。
2. **同一账号、同一代理、同一时段，Python 9.11 生产镜像实测几乎相同**
   （10 分钟）：
   - Python `ParallelDownloader` 2 senders / 512 KiB：**0.194 MB/s**，74 floods；
   - Python `download_media` 单流 / 247 MB 文件自动 256 KiB：**0.183 MB/s**，仅 4 floods；
   - Rust rust15 2 senders：**0.187 MB/s**，68 floods。
   三种实现的字节率在 ±5% 内，**不存在代码级 2.7× 差异**。
3. **当前主因是 Telegram 路径的账号/代理时段性限速**，不是 TCP 数或 chunk 大小：
   - 同一个 SOCKS5 代理到非 Telegram 的 `proof.ovh.net` 可跑 **1.09–1.24 MB/s**；
   - 生产主机直连 Telegram DC 443 **被阻断**；直连 Cloudflare 仅 0.13–1.29 MB/s；
   - 当前 Telegram 下载会在 **0.384 MB/s（空闲后前 5 分钟）→0.126 MB/s（后 5 分钟）**
     之间衰减，两段都 **0 条 FloodWait**；重启后甚至 0.05 MB/s 且 0 flood。
   这说明限速是一个**随时间变化的字节配额/路由状态**，不是请求/连接/睡眠策略。
4. **137 GB/天 是真实的历史下载，但属于更高的限速状态**：DB 的
   `download_date` 与文件 mtime 逐日吻合（12-01 1278 个文件 212.1 GB 全部同日
   落盘），不是记账造假；但历史日速率从 2.45 MB/s（12-01 日均）降到
   1.43（12-08）、0.52（12-09）、0.18–0.05（12-10）。当前账号
   `premium=false`、`restricted=false`，历史是否为 Premium 或不同代理节点无法
   从只读数据证明。
5. **没有可提交的代码级吞吐修复**：Python 的 chunk/多 sender/单流路径今天与
   Rust 同速；继续加连接或调 flood 阈值不会增加字节，只会增加 flood/风险。
   唯一可选的工程改动是“高 flood 时自适应回退单流”以降噪，但不提升吞吐，本轮
   不改。多 TCP 的 `DownloadPool` 仍保留（它已与 Python 传输形态对齐，等外部
   限速恢复后才有意义）。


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

`FLOOD_PREMIUM_WAIT` 是 Telegram 对非 Premium 账号的正常下载限速，不是错误。
这 1,000+ 次 sleep 在修复前由 1 条 TCP 承担；后来 A/B 证明 2/4 条真实 TCP
也只是增加 flood 次数，字节率不变（见 1.6）。

### 1.5 串行/相册/part 证据

- 媒体目录中同一时刻只有 1 个 `.part` 在增长（本次为 239→245 MB 的
  `6271408067619849326_…mp4.part`，mtime 每秒变化）；其余 `.part` 是历史残留。
- `Batch checkpoint` 的 `AlbumBoundary` 只提交消息批次，不是并行下载；Python
  和 Rust 都是**串行处理媒体**。
- `FILE_REFERENCE_EXPIRED` 刷新后从 `.part` 的已对齐前缀续传（媒体码
  `media.rs` 的 `plan_part` / `resume_plan`），不会制造 gap；日志里的
  “retrying from byte 0” 是 part 本身为 0 的新文件，不是刷新丢 offset。

### 1.6 生产 A/B：连接数翻倍没有增加字节（2026-12-10）

| 实现 / 配置 | 时长 | 接收/写入字节 | 速率 | FloodWait | 备注 |
| --- | ---: | ---: | ---: | ---: | --- |
| Rust rust15, `CONNECTIONS=2` | 10 min | ~112 MB | **0.187 MB/s** | **68** | 用户 A/B |
| Rust rust15, `CONNECTIONS=4` | 10 min | ~112 MB | **0.187 MB/s** | **121** | 用户 A/B，无 scaling |
| Python 9.11 `ParallelDownloader`, 2 senders / 512 KiB | 10 min | 116,391,936 | **0.194 MB/s** | 74 | 同 session/proxy，受控 |
| Python 9.11 `download_media` 单流，247 MB → 256 KiB | 10 min | 109,576,192 | **0.1826 MB/s** | **4** | 同上 |
| Python 9.11 `ParallelDownloader`, 4 senders | 5 min | 89,128,960 | 0.297 MB/s* | 64 | 前 4 分钟约 0.20，最后 20 s 突发 15.7 MB/0.786 MB/s、0 新 flood；不是稳定 2× |
| Rust 当前分支私有副本，空闲后第 1 个 5 min | 5 min | 115,343,360 | **0.384 MB/s** | **0** | 同一账号，私有 DB/media |
| Rust 当前分支私有副本，紧接第 2 个 5 min | 5 min | +37,748,736 | **0.126 MB/s** | **0** | 同一 `.part` 续传，速率衰减 |
| 生产 rust15 恢复后 5 min | 5 min | RX 19,233,600 | 0.064 MB/s | **0** | 当前代理/Telegram 路径更慢 |

\* 5 分钟样本受“配额窗口”影响；同一 4 连接实现的 flood 率为 64/5min =
12.8/min，与 Rust 4 连接的 121/10min = 12.1/min 基本一致，说明请求/flood 行为
已对齐，差异只是采样窗口内的突发。

**判定**：2→4 连接时 flood 次数增加 ~78%，字节完全不变；Python 2 连接与
Rust 2 连接同速；Python 单流只有 4 次 flood 但也同速。因此**限速单位是
“每账号/每路径的字节率”，不是 TCP 数或请求数**。

### 1.7 限速随时间变化，且不是代理总带宽

- 空闲约 40 min 后，Rust 私有副本第 1 个 5 min：**0.384 MB/s、0 flood**；
  紧接着第 2 个 5 min：**0.126 MB/s、0 flood**。同样是 2 条 sender、512 KiB、
  同一 `.part` 续传；唯一变量是时间和已消耗字节。
- 生产恢复后的 5 min：0.064 MB/s、0 flood、0 `read 0 bytes`；同一时段
  `curl` 经 7891 到 `proof.ovh.net` 为 **1.24 MB/s**，7893 为 **1.09 MB/s**。
- 生产主机直连 `proof.ovh.net` 反而只有 **0.132 MB/s**；直连 Telegram
  `91.108.56.187:443` 被阻断。代理不是总带宽瓶颈，Telegram 路径才是。
- 当前账号 `get_me()`：`premium=False`、`restricted=False`、`scam=False`；
  没有可见的账号封禁标记。

结论：**当前 0.05–0.19 MB/s 是 Telegram 账号/IP/代理出口路径的时段性配额**，
不是 Rust 的 chunk/sender/flood 实现；历史 1.36–2.45 MB/s 是另一个限速状态。


## 2. 代码级差异表（初版假设 vs 实测）

| 维度 | Python 生产（9.11 镜像 / Telethon 1.46） | 修复前 Rust | 2026-12-10 A/B 判定 |
| --- | --- | --- | --- |
| 每个大文件的 TCP 连接 | `ParallelDownloader._build_senders` 创建 `connections` 个独立 `MTProtoSender`；生产 `CONNECTIONS=2` → 2 条 | 修复前在同一个 `Client`/`SenderPool` 上并发 N 个 `iter_download`；grammers 每个 DC 只 `find` 一条连接 → **1 条** | 初版主假设；rust15 已改成 2/4 条真实 sender，但 2→4 **字节不变** → **当前不成立** |
| 每条连接的请求数 | 每个 worker 循环一次一个 `upload.getFile` | 修复后同样一个 sender 一个请求 | 不是差异（flood 率 6.8/min vs Python 7.4/min；4 连接 12.1 vs 12.8/min） |
| sender 生命周期 | 每个文件建 sender、结束时关闭；DC auth key 缓存 | rust15 持久 pool | 不是字节差异 |
| chunk / part | 并行 512 KiB；单流 `download_media` 按文件大小 128/256/512 KiB | 并行 512 KiB；单流固定 512 KiB | 不是差异（Python 单流 256 KiB 与 Rust 并行 512 KiB 同为 0.18–0.19 MB/s） |
| 媒体并发 | 串行，一个文件完成再下一个（相册只做批次边界） | 同样串行 | 否 |
| Flood 吸收 | `_call` 按 `CONSTRUCTOR_ID` 写 `_flood_waited_requests`，<=60 s 睡眠后重发**同一请求**；`_request_retries=5` | grammers `AutoSleep` 每请求 `tries=1`、threshold 60；外层 `media.rs` <=60 时 Absorb 并从 `written` 重建窗口 | 机制相近；Rust 重试更少，属次要。A/B 中 Python 单流只有 4 次 flood、Python 2 sender 74 次、Rust 2 sender 68 次，字节都约 0.19 MB/s → **不构成当前差距** |
| 单流请求大小 | 128 KiB (≤100MB) / 256 KiB (≤750MB) / 512 KiB (>750MB) | 固定 512 KiB | 不解释（同一 247MB 文件 Python 256 KiB 与 Rust 512 KiB 同速） |
| 文件引用过期 | `_iter_download` 内 `msg_data` 原地刷新并续传 | 外层 refresh + `.part` 对齐续传（已验证） | 否（不是 offset 丢失） |
| 代理 | 同一 `socks5://192.168.31.10:7891` | 同一代理 | 否；代理到 proof.ovh 1.24 MB/s，Telegram 路径才慢 |

### 2.1 grammers 源码证据

`grammers-mtsender-0.12.0/src/sender_pool.rs`：

- `process_request` 先 `self.connections.iter().find(|connection| connection.dc_id == dc_id)`；
  只有找不到才 `create_connection`。同 DC 的后续请求全部 `rpc_tx.send` 到同一条
  `run_sender`。
- `SenderPoolHandle` 的公开 API 没有 `add_connection`/`connect_more`。
- 因此修复前的 `PARALLEL_DOWNLOAD_CONNECTIONS=2` 只是“同一条 TCP 上 2 个在途
  请求”，不是 2 条 TCP。T2 的 `tmp/t2/research.md` 也记录过这个限制。

### 2.2 Python 源码证据

`telegram_archive/parallel_download.py`：

- `_worker` 每个 sender 一次只发一个 `GetFileRequest`；
- `_build_senders` 对 home DC 或 `FileMigrate` 后的 DC 连接 `n` 个独立
  `MTProtoSender`（`_connect_many`），全部共享同一 auth key；
- `config.py:811`：`PARALLEL_DOWNLOAD_CONNECTIONS` 默认 4，clamp 2..8；
  生产 `.env` 是 2。
- 生产镜像里的 `telegram_backup.py` 与仓库 current 版本逐行一致（仅多两行
  Alembic 启动日志）；Telethon 1.46 的 `supports_parallel_download` 所检查的
  `_get_dc/_connection/_call/_log/session/_init_request/_borrow_sender_lock/_proxy`
  全部存在 → Python 生产确实走这条路径。
- 单流 fallback `client.download_media` 使用
  `utils.get_appropriated_part_size(file_size)`：≤100MB 128 KiB、≤750MB 256 KiB、
  >750MB 512 KiB；`_iter_download` 每次一个请求，`msg_data` 支持原地刷新引用。
- 没有任何跨媒体 `asyncio.gather`/worker 池；`telegram_backup.py` 仍是串行
  消息/媒体循环。

### 2.3 初版“2.3–2.7× 来自连接数”为什么被推翻

- 历史 Python 20 日均值 117.5 GB/天 ≈ 1.36 MB/s，Rust 12-09 44.7 GB/天
  ≈ 0.52 MB/s，比率 2.6×，初版据此推断“1 条 TCP vs 2 条”。
- 但 rust15 实测 **2 条与 4 条都是 0.187 MB/s**；Python 2 条 0.194、单流
  0.183。连接数翻倍只把 flood 从 68 增到 121 次，字节不变。
- 因而 2.7× 不能由连接拓扑解释；更合理的是**历史与当前的外部限速状态不同**
  （账号 Premium/配额、代理出口节点、Telegram 对该 IP/账号的时段性限速）。
  本报告能证明“历史字节是真的”和“当前所有实现同速”，不能证明历史状态的
  具体原因；需要账号订阅记录或代理节点切换日志才能定论。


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

### 4.3 实测 before/after（取代初版预测）

| 场景 | 连接/实现 | 实测吞吐 | 结论 |
| --- | --- | ---: | --- |
| rust15, `CONNECTIONS=2` | 2 真实 TCP，各 1 请求 | **0.187 MB/s** | 当前外部限速 |
| rust15, `CONNECTIONS=4` | 4 真实 TCP | **0.187 MB/s** | 无 scaling |
| Python 9.11 parallel 2 | 2 真实 sender / 512 KiB | **0.194 MB/s** | 与 Rust 同速 |
| Python 9.11 single | 1 sender / 256 KiB | **0.183 MB/s** | 与并行同速，flood 更少 |
| Python 9.11 parallel 4 | 4 真实 sender | 0.297 MB/s（5min 样本，含尾段突发） | 仅短窗口突发，不是稳定 2× |
| Rust 私有副本（空闲后） | 2 真实 TCP | 0.384 → 0.126 MB/s（两个连续 5min） | 时间/配额驱动 |
| 生产恢复后 | 2 真实 TCP | 0.064 MB/s（5min，0 flood） | 当前路径更慢 |

**137 GB/天 在当前状态下不可达**：0.18 MB/s ≈ 15.5 GB/天。只有外部限速状态
恢复到历史 1.36–2.45 MB/s，才可能重新达到 90–210 GB/天。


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

## 6. 生产状态与部署建议（A/B 后）

1. 生产已是 **rust15 + 2 条真实 sender**；`.env` 在 2026-12-10 11:45 UTC 恢复后
   仍为 `ENABLED=true`、`CONNECTIONS=2`、`PART_SIZE_KB=512`、`MIN_SIZE_MB=20`。
2. **不要**为了追 137 GB/天再加到 4 条：实测 2/4 同速，4 条只增加 FloodWait。
   当前建议保持 2，或临时 `PARALLEL_DOWNLOAD_ENABLED=false` 以降 flood 噪声
   （Python 单流 0.183 与并行 0.194 同速）。
3. 当前没有新代码需要部署；本报告只更新结论/A-B。多 TCP 的 `DownloadPool`
   保留，等外部限速恢复后再评估其价值。
4. 若回滚代码：回到 `rust13` 镜像或 `PARALLEL_DOWNLOAD_ENABLED=false`；
   无 DB/schema 迁移，`.part` 可跨版本续传。
5. 观察 6 h 窗口的 `Batch checkpoint` GB/h、`FLOOD_PREMIUM_WAIT`/h 和
   `/proc/net/dev`；如果 0.18 持续，问题不在仓库里。


## 7. A/B 已完成项与后续外部实验（不改风控阈值）

### 7.1 已完成（2026-12-10，同账号/同代理）

- 生产 rust15：2 vs 4 连接各 10 min，均 0.187 MB/s；flood 68 vs 121。
- Python 9.11 生产镜像（私有 session/DB，生产 backup 暂停）：
  parallel2 0.194 MB/s/74 floods；single 0.183 MB/s/4 floods；parallel4
  5 min 0.297（含尾段突发）。
- Rust 当前分支私有副本：空闲后第 1 个 5 min 0.384 MB/s/0 floods，紧接第 2 个
  5 min 0.126 MB/s/0 floods。
- 代理到 proof.ovh：7891 1.24 MB/s、7893 1.09 MB/s；直连 Telegram 被阻断。
- 结论：当前差距不是代码；短窗口速率会随空闲/已消耗字节变化。

### 7.2 后续按优先级（需要外部条件）

1. **换 Telegram 代理节点/出口**（最高优先级，不需要换账号）：
   - 同账号、同私有 harness、10 min 单流；只改 Clash/代理的 Telegram 规则节点
     或 SOCKS5 端口；
   - 若 >0.5 MB/s，说明是当前出口节点/IP 被限速；保留该节点并再测 2/4 连接；
   - 若仍 ~0.18，进入第 2 项。
2. **确认 Telegram Premium 历史/当前状态**：
   - 当前 `get_me().premium=false`；若 12-08 前后 Premium 到期，历史 137 GB/天
     就有了直接解释；
   - 如可临时开通 Premium，重复 10 min 单流；预期显著高于 0.18 MB/s。
3. **同代理换第二个账号**（若可用）：
   - 第二账号 10 min 单流 >0.5 MB/s → 当前账号被限速；
   - 第二账号也 ~0.18 → 代理出口/IP 或线路。
4. **空闲配额实验**（已部分完成）：
   - 空闲 30 min 后连续测两个 5 min；记录“首段/次段”差；
   - 用于确认配额窗口长度，不用于追数字。
5. **可选单流对照**：
   - `PARALLEL_DOWNLOAD_ENABLED=false` 跑 10 min；预期同 0.18 MB/s，但
     FloodWait 明显更少（Python 单流 4 次/10min vs 并行 74 次）。若确认，可在
     当前限速期作为降噪运行模式。

### 7.3 实验安全约束

- 任何时候只允许一个 Telegram client 使用该 session；先
  `docker compose stop telegram-backup`，记录 `download_date`/`.part`/`status`，
  私有复制 `.session`/DB 后运行，结束立即 `docker compose up -d`。
- 私有 harness 不写生产 DB/media；使用 `/tmp` 私有目录，结束删除 session 副本。
- 不提高 `MEDIA_FLOOD_SLEEP_THRESHOLD`、不加连接数、不绕过 FloodWait；所有
  `FLOOD_PREMIUM_WAIT` 仍按服务器秒数睡眠。
- 预期：若第 1/2/3 项任一得到 >0.5 MB/s，历史 137 的外部原因即被定位；若全部
  仍 ~0.18，则接受当前账号/IP 的 Telegram 限速，代码不再改动。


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
- A/B 原始结果：`docs/rust/backup-speed/ab-results.json`（含每次运行字节、
  请求、flood、时长；生产停止/恢复时间；私有 session 已删除）。
- Python 参考：`/home/hsy/project/nas/telegram-archive/telegram_archive/parallel_download.py`、
  `telegram_archive/telegram_backup.py`、`telegram_archive/config.py`
- Python 生产镜像：`localhost/drumsergio/telegram-archive:9.11.0`，
  `/app/telegram_archive/parallel_download.py` 与本仓库逐行一致；
  `telethon.__version__=1.46.0`，`supports_parallel_download` 所有属性为 True。
- grammers 0.12：`grammers-mtsender-0.12.0/src/sender_pool.rs`、
  `grammers-client-0.12.0/src/client/files.rs`
- Telethon 1.44/1.46 `_call`/`_iter_download`：本地 wheel
  `/tmp/telethon-dl/pkg/telethon/client/{users.py,downloads.py}`，以及镜像内
  `/app/.venv/lib/python3.15/site-packages/telethon/client/`。
- 生产 backup 暂停/恢复：2026-12-10 10:52–11:45 UTC；恢复后日志确认
  `2 independent sender connection(s)`，`.part` 继续增长。
- 2026-12-10 17:24 后的 `read 0 bytes` 是代理/网络故障，单独记录，不作为代码
  基线。

## 9. 结论边界

- **已证明**：同账号/同代理/同文件，Python 9.11 parallel2 0.194 MB/s、single
  0.183 MB/s、Rust rust15 parallel2 0.187 MB/s；2→4 连接字节不变。当前差距
  **不是 Rust chunk/sender 代码**。
- **已证明**：当前 Telegram 路径 0.05–0.19 MB/s 时，代理到非 Telegram 仍有
  1.24 MB/s；账号 `premium=false` 且无 restricted 标记；速率会随时间/空闲
  变化（0.384→0.126 MB/s，0 flood）。
- **未证明**：历史 137 GB/天 的具体外部原因（Premium、代理节点、IP 限速历史）
  只能通过订阅记录/换节点/第二账号实验定位；本报告不猜。
- **代码级可修项**：没有能提升当前字节率的项。可选的降噪改动是把 Rust 的
  `AutoSleep tries=1` 对齐 Telethon 的 `_request_retries=5` 或高 flood 时回退
  单流，但 A/B 显示单流/并行/Python/Rust 同速，不值得为此再改生产。
- **不要**为 137 GB/天增加连接或调整 flood 阈值；当前 0.18 MB/s ≈ 15.5 GB/天
  是账号/路径上限，加并发只会增加 FloodWait 次数。
