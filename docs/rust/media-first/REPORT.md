# media-first — 旧媒体优先回填，新消息暂停

- 分支：`backup-media-first`（基于 `rust-only-v1@aa858c8`）
- 实现提交：`498c555`（`backup: media-first backlog drain holds new-message sweep`）
- 范围：只改本 worktree；未部署、未 push、未 merge，未碰生产容器/DB/主工作树；未改 `.env`、无 schema/Alembic 变更。
- 目标：旧 pending 媒体没下完之前，不推进“新消息”这条工作流；不重下已有文件，不重扫 148k 条已存消息。

## 1. 现状证据（来自用户提供、只读）

| 项 | 值 |
|---|---:|
| 消息游标 | `last_message_id=176231`（已到最新） |
| 已下载媒体 | 18,071 行，约 2.5 TB（不能动） |
| 待下载媒体 | 144,969 行（`downloaded=0 AND skip_reason IS NULL`），约 20.6 TiB |
| 历史 oversize | 4,400 行，仍由 `skip_reason='oversize'` 排除 |
| pending 日期跨度 | 约 2022-03 至 2026-12 |
| 媒体盘可用 | 约 13 T |
| 现有每轮预算 | `MEDIA_RUN_BUDGET_GB=64`，`MEDIA_DISK_RESERVE_MB=512` |

事故链路：`d29d133` 引入容量 guard 后，guard 触发时原实现让消息 sweep 继续。一次约 7.4 h 的轮次同步了 148k 条消息、媒体字节为 0，游标因此越过大量未下载媒体。Python 参考 `_process_message` 是媒体跟着消息走，媒体失败会冻结游标；本轮按用户选择实现“B：旧媒体全部下完之前新消息也暂停”，但用现有 pending 媒体行做队列，**不回退 `sync_status`、不重扫历史消息**。

## 2. 实现逻辑

### 2.1 严格媒体优先队列（`src/telegram/media.rs`）

新增 `run_media_backfill`，在每轮 `backup_chat`/dialog sweep 之前运行：

- 选择条件与现有 pending drain 完全一致：`account_id`、`downloaded=0`、`skip_reason IS NULL`、`message_id IS NOT NULL`、非 metadata-only、`download_attempts < MEDIA_MAX_DOWNLOAD_ATTEMPTS`，再加现有大小/类型/MIME/`SKIP_MEDIA_CHAT_IDS` 过滤。
- 严格按 `(message_id, id)` 升序，每批用 keyset（`after`）翻页，**不 OFFSET、不重复扫描已处理区间**。`message_id` 是媒体表唯一的持久排序键；同一聊天内它随时间递增，因此是“最旧优先”的可用近似，跨聊天不是日历时间序（见风险）。
- 每批最多 `PENDING_MEDIA_DRAIN_BATCH_LIMIT`（默认 10）行，但循环会一直取下一批，直到队列空、容量 guard/磁盘/预算触发、或 `MEDIA_BACKFILL_MAX_SECONDS` 到点。
- 批内仍按选定顺序逐条下载；消息描述按聊天批量 `getMessages` 取，下载逐条走现有 `download_for_message_with_peer`，复用 `.part` 续传、refresh、attempt 计数和 `upsert_media`。
- 结束条件与环境：
  - `remaining_pending` 用同一套过滤条件重新计数；为 0 才允许消息 sweep。
  - `capacity guard`（`MEDIA_RUN_BUDGET_GB`/`MEDIA_DISK_RESERVE_MB`）或墙钟到点：本轮直接结束，不进入 sweep。
  - 队列在内存中没有持久 cursor：崩溃/重启后再次从最旧 pending 开始；已 `downloaded=1` 的行自动离开队列。
- 日志前缀固定为 `Media-first backfill:`，包含 eligible pending 数、当前批次 oldest `message_id`、processed/downloaded/skipped/failed、最终 `pending X -> Y`、stop 原因（`media backlog clear` / `capacity guard` / `wall-clock limit` / `retryable failures remain`）。

### 2.2 正常 sweep 的游标不越过未下载媒体（`capture.rs`、`backup.rs`）

`capture::process_message` 现在返回两个标记：

- `media_blocks_cursor`：媒体行是“可行动 pending”——`downloaded=0`、无 `skip_reason`、非 metadata-only、attempts 未到上限。
- `media_capacity_paused`：该标记来自本轮的容量 guard latch，用于日志区分“容量暂停”与“临时失败”。

`backup_chat` 的行为：

- 不阻塞时 `running_max = max(running_max, message_id)`，与旧逻辑相同。
- 阻塞时**不推进 `running_max`**；消息和 media 行仍可入 batch/库，然后立即 `flush_and_checkpoint`（新 `BatchFlushReason::MediaPending`）并 `break`。`sync_status` 停在最后一条媒体已完成的消息。
- 明确的 `oversize`、`filtered`、attempt 已达上限、metadata-only、YouTube 配置拒绝都**不阻塞**；attempt 已达上限的行由 attempt 计数标记，队列和游标都不会再被它卡死。
- 该不变量在开关关闭时也生效；`MEDIA_BACKFILL_FIRST` 只控制“是否在 sweep 前清空整条 backlog”，不关闭游标安全修复。

### 2.3 失败/重试收敛

- 真实下载失败沿用 `download_for_message_with_peer`：无进展 attempt +1，有进展不 +1；到 `MEDIA_MAX_DOWNLOAD_ATTEMPTS` 后行保留但不再被选择（`count_capped_pending_media` 计数并 WARNING）。
- 严格队列中，消息/peer 获取失败也记一次 attempt（否则一个永久不可达聊天会让队列永远非空）；连续失败最终收敛到 cap。
- YouTube 链接预览在 `DOWNLOAD_YOUTUBE_VIDEOS=false` 时是明确配置拒绝：严格队列会把它 retire 到 attempt cap，避免“每次选中、每次跳过、永不结束”。提高 attempt 上限或开启该类型后可重新进入队列。
- 消息已删除、媒体类型被编辑改变、消息 id 非法等永久情况同样记 attempt 并继续队列。

### 2.4 显式 viewer 下载请求

- 严格模式下，`backup_account` 在 backlog 未清空时**不运行** explicit request pass，也不运行 pre-sweep pending drain；请求保持 queued，排在旧 pending 后面。
- backlog 清空后才按原顺序处理 explicit requests，再 sweep。这样新请求不会在 strict 轮次里抢在旧 pending 前。
- 独立的 idle `media_request_worker`（只在 `backup_lock` 空闲时运行）仍可服务明确的用户请求；它是用户显式操作，不是自动新消息抓取。生产 `ENABLE_LISTENER=false` 时不会有 listener 新消息写入。报告明确这一取舍。

### 2.5 兼容性

- `ENABLE_LISTENER=false`、`SCHEDULE`、`MEDIA_ALLOW_OVERSIZE=false` 均未改变语义；listener 代码未改。
- 无 schema/迁移；只使用现有 `media` 列和索引。`media_row_blocks_cursor` 是纯函数。
- 容量预算、reserve、`.part`、attempts、reconcile 全部复用现有实现。

## 3. 新配置

| Env | 默认 | 作用 |
|---|---:|---|
| `MEDIA_BACKFILL_FIRST` | `false` | 开启严格旧媒体优先：sweep 前清空 eligible pending；未清空则本轮不 sweep。默认关闭，保持旧行为。 |
| `MEDIA_BACKFILL_MAX_SECONDS` | `0` | 单轮媒体优先 pass 的墙钟上限；`0` 表示只由容量 guard/预算/队列限制。 |

生产 `.env` 未改；后续切换时再设置。`MEDIA_RUN_BUDGET_GB`/`MEDIA_DISK_RESERVE_MB` 保持原值即可（可评估加盘后调整预算）。

## 4. 测试

`cargo test --lib`：**170 passed**（基线 163，新增 7），全部离线：

- 开关关闭 = 不运行 backfill，sweep gate 保持旧行为。
- 开关开启 + pending 非空 = gate 不允许 sweep；pending 归零才恢复。
- 最旧优先 + keyset：乱序插入的行按 `(message_id, id)` 返回，跨 batch 不重复、不倒退。
- 选择排除：`downloaded=1`、显式 `oversize`/`filtered`、attempt cap、metadata-only、NULL message_id。
- 游标阻塞：仅 actionable pending 阻塞；显式 skip、attempt cap、metadata-only 不阻塞。
- 崩溃/重启：无持久 cursor，下一轮从剩余最旧 pending 继续。
- 容量/墙钟/策略拒绝：现有容量纯函数测试继续通过；YouTube 配置拒绝会 retire 到 attempt cap，不永久卡队列。

验证命令：

```text
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --lib
```

未运行真实 Telegram 全量下载/生产 soak；未部署、未 push、未重启生产。

## 5. 生产切换 / 回滚（本轮未执行）

前置（需要用户另行批准并操作）：

1. 确认 backup 容器仍 stopped，数据未动；做 DB/媒体盘快照或至少记录 `sync_status`/pending 计数。
2. 在 `.env` 增加 `MEDIA_BACKFILL_FIRST=true`；如需硬性让出，再加 `MEDIA_BACKFILL_MAX_SECONDS=21600`。保持 `MEDIA_RUN_BUDGET_GB=64`、`MEDIA_DISK_RESERVE_MB=512`、`MEDIA_ALLOW_OVERSIZE=false`。
3. 启动新 build。首轮日志应出现 `Media-first backfill: N eligible pending media row(s)`；若 N=0 则 `backlog clear; message sweep may run`，否则本轮结束且 `sync_status` 不前进。
4. 观察：`Media-first backfill:` 的 pending 数单调下降、下载字节/日志进展；`sync_status.last_message_id` 在 backlog 未清时保持 176231 不动。

回滚：

- 立即止血：`MEDIA_BACKFILL_FIRST=false` 并重启；backfill 队列不再运行，恢复旧 sweep 流程。注意：本次提交的“未下载媒体不越过游标”不变量仍生效（这是修复，不是开关行为）；若要完全恢复旧代码，需要 revert 本提交。
- 不重下保证：所有选择仍是 `downloaded=0`；已 `downloaded=1` 的文件不会被队列选中。回滚不会删除或重写已有媒体文件。

## 6. 风险 / 需要产品决策

1. **容量硬冲突**：20.6 TiB pending 远大于 13 T 可用盘。开启严格模式后，回填到磁盘 reserve 就会停住，新消息会持续暂停，直到加盘/调大 `MEDIA_RUN_BUDGET_GB`/缩小媒体范围。代码不承诺 13 T 能装下 20.6 TiB。
2. **64 GB/轮**：若维持默认预算，需要约 323 轮才能跑完 20.6 TiB（未计失败/重复），按每日调度接近一年；回填期间新消息暂停。需要用户决定加盘、提高预算或缩小范围。
3. **排序语义**：队列按全局 `message_id` 升序，不是跨聊天的 `messages.date`。同一聊天内 message id 随时间递增；跨聊天时新聊天的低 id 可能早于老聊天的高 id。没有 schema/索引变更，无法在 keyset 下同时按日历日期排序。若必须严格日历序，需要后续加索引/快照队列设计。
4. **显式请求 / listener**：strict 轮次内请求排旧 pending 后；但 backup 锁空闲时的 request worker 仍可下载用户明确请求的媒体。`ENABLE_LISTENER=true` 时 listener 会按原逻辑抓新消息和媒体，不受严格队列约束；生产是 `ENABLE_LISTENER=false`，strict 语义只在备份轮次内。若要求“任何新请求/新消息都必须等 backlog”，需要另行 gate request worker 和 listener。
5. **墙钟默认 0**：默认只靠 64 GB 预算和磁盘 guard 限制单轮；如果一轮预算很高，单轮可能运行很久。可用 `MEDIA_BACKFILL_MAX_SECONDS` 限制。
6. **不可达聊天**：严格队列对消息/peer 获取失败记 attempt，最终 cap 会让其退出队列；这会把“长期不可达”当作失败处理，需提高 attempt 或人工处理才能重试。
7. **需 soak**：尚未在真实 Telegram 上验证 64 GB 轮次的吞吐、FloodWait、`.part` 续传和重启恢复；上线前建议只读观察首轮日志和 DB 游标。

## 7. 改动文件

- `src/config.rs`：`MEDIA_BACKFILL_FIRST`、`MEDIA_BACKFILL_MAX_SECONDS`
- `src/telegram/media.rs`：`run_media_backfill`、oldest keyset selection、策略拒绝 retire、`media_row_blocks_cursor`、共享 pending selection prelude
- `src/telegram/capture.rs`：`ProcessedMessage.media_blocks_cursor` / `media_capacity_paused`
- `src/telegram/backup.rs`：strict backfill gate、sweep 游标阻塞、`BatchFlushReason::MediaPending`
- `docs/rust/OPERATIONS.md`：新 env 说明与示例
- `docs/rust/media-first/REPORT.md`：本报告
