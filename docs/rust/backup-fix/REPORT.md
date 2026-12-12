# backup-fix — 容量优先的备份可靠性修复

- 分支：`backup-fix`（基于 `rust-only-v1@cd1f5cd`）
- 范围：只改 backup/媒体代码与文档；未部署、未重启生产、未 push、未碰主工作树；未改 `src/web/public.rs`/前端/DB schema。
- 输入审计：`tmp/backup-audit/REPORT.md` 及证据（2026-12-09 14:52–15:17 UTC 只读快照）。
- 审计结论优先：`retrying from byte 0` 是“新文件首次 `upload.getFile` 即过期、part 仍为 0”，不是 refresh 丢 offset；36 次过期刷新全部成功，有一次从 160,432,128 字节续传，当前 run 活动 `.part` 240MB→500MB→完成 631MB。**因此本轮没有改动 refresh/resume 的 offset 逻辑**（此前尝试的改动已撤销）。

## 1. 默认策略（本轮收口）

| Env | 默认 | 行为 |
|---|---:|---|
| `MEDIA_DISK_RESERVE_MB` | `512` | 下载前用媒体盘 `statvfs` 检查可用空间；低于 512 MiB 时停止/跳过媒体下载并 WARNING。消息同步继续，媒体行保留为 pending。`0` 关闭检查。 |
| `MEDIA_RUN_BUDGET_GB` | `64` | 每轮 backup 最多完成 64 GiB 新媒体字节；达到后本轮停止开始新下载。`0` 不限制。 |
| `MEDIA_ALLOW_OVERSIZE` | `false` | 默认不放行历史 `skip_reason='oversize'`（生产 4,400 条约 863 GB）。显式 opt-in 且释放总量能放进 `free - reserve` 时才清。 |
| `CHECKPOINT_MAX_SECONDS` | `300` | batch 未满 100 条时，最多 5 分钟就提交一次并写 `sync_status`。`0` 关闭。 |
| `CHECKPOINT_MAX_MEDIA_MB` | `512` | 本 batch 新完成媒体达到 512 MiB 即提交/checkpoint。`0` 关闭。 |
| `PENDING_MEDIA_DRAIN_BEFORE_SWEEP` | `true` | 每轮 dialog sweep 前先跑一次有界 pending drain，低于 cursor 的 `.part` 不再被整轮 sweep 饿死。 |
| `PENDING_MEDIA_DRAIN_INTERVAL_SECONDS` | `3600` | sweep 期间在 batch/album checkpoint 处至多每小时再跑一次 pending drain。`0` 恢复“仅 sweep 结束后”。 |
| `PENDING_MEDIA_DRAIN_BATCH_LIMIT` | `10` | 单次自动 drain 最多处理 10 行。 |
| `PENDING_MEDIA_DRAIN_MAX_SECONDS` | `300` | 单次 drain 的墙钟预算；0 为不限。 |

容量默认值可按部署调整；生产当前 13T 可用，512 MiB 底线不会误停。

## 2. 实现要点

### 2.1 checkpoint 与进度解耦（`src/telegram/backup.rs`）

- 新增 `BatchFlushReason` / `batch_flush_reason`：满 `BATCH_SIZE`、跨相册（`grouped_id` 变化）、`CHECKPOINT_MAX_SECONDS`、`CHECKPOINT_MAX_MEDIA_MB` 四种提交边界。
- 新增 `flush_and_checkpoint`：partial flush（时间/字节/相册）**强制**写 `store::update_sync_status`，不受 `CHECKPOINT_INTERVAL > 1` 影响；完整 batch 仍沿用原 interval 语义。
- 相册边界在“下一条消息处理之前”提交上一相册，不会把网络下载拖进边界判断。
- 消息/媒体写入继续走现有 `insert_messages_batch`/`upsert_media` 的 upsert；cursor `update_sync_status` 单调取大。partial commit 之后崩溃/重扫只会重复 upsert，不重复插行、不回退 cursor。
- `MediaRow` 新增非数据库字段 `freshly_downloaded`；字节阈值只统计本轮真正写入的完成文件，复用已存在目标不会把 batch 误判为“大流量”。

### 2.2 pending drain 提前/可配置（`src/telegram/media.rs`、`backup.rs`）

- `retry_pending_media_downloads(..., limit)` 增加行数参数；`backup_account` 在 sweep 前跑一次，sweep 中在 checkpoint 后按 interval 跑，整轮结束仍保留一次。
- 单次 drain 有行数 + 墙钟预算；预算耗尽即停止，未处理行保持 pending。
- 选择顺序改为“先已重试过的行（attempts>0），再 attempts/id”，并在 Rust 侧把已有非空 `.part` 的行按 part 长度降序优先。这样 63%/94% 的旧 part（如 message 23,019 的 721 MB）会先被续传，而不是排在 4,400 条 fresh 行之后。
- 每轮 `backup::run` 开始重置媒体容量计数器；listener 启动也重置，避免 listener 继承 backup 的暂停状态。

### 2.3 attempt 计数（`src/telegram/media.rs`）

- `attempts_after_failure(previous, made_progress)`：本轮 part 有增长（`part_len` > 起始值）时不增加生命周期 `download_attempts`；完全无增长才 +1。
- 因此 refresh 成功重试、或下载中途有进展但本轮最终失败，不会把 63%/94% 的 part 在 5 次代理抖动后永久放弃；连续真正无进展的失败仍按原规则收敛到 `MEDIA_MAX_DOWNLOAD_ATTEMPTS`。
- 对于 attempts 已达上限但 `.part` 仍有字节的行，打 WARNING 且**不删除** part，提示人工复核或提高上限。

### 2.4 容量 guard（`src/telegram/media.rs`）

- `media_capacity_stop` 是纯函数：`run_bytes >= budget`、或 `free < reserve + next_bytes` 则停止；`free=None` 时只检查预算。
- `available_disk_bytes` 用 `libc::statvfs`（`f_bavail*f_frsize`）读媒体盘。`next_bytes` 用声明大小减去已有 part 长度，续传时不会按整文件大小保守误停。
- 一旦触发即本轮 latch；后续每个媒体在进入网络前返回 pending `failed_row`，不扣 attempt、不标 `downloaded`、不删除任何文件。消息继续入库，pending 行随 batch checkpoint 提交，**不产生“媒体未下载且未入 pending”的 gap**。
- `MEDIA_ALLOW_OVERSIZE` 默认 false；`reconcile_media_skip_reasons` 的 filtered 清理/重分类仍执行，`oversize` 只在 opt-in 且 `sum(oversize file_size) <= free - reserve` 时清。否则 WARNING/INFO 记录 deferral。

### 2.5 reconcile 语义（`src/telegram/media.rs`）

- 复刻 Python `adapter.py:6504-6575`：先清后标；清 `downloaded=1` 和条件已不成立的行；只标 `downloaded=0 AND skip_reason IS NULL` 的当前超限/白名单外行；metadata-only 两边都排除。
- 支持 `DOWNLOAD_MEDIA_TYPES`、`DOWNLOAD_DOCUMENT_MIME_TYPES`/extensions、`SKIP_MEDIA_CHAT_IDS`；SQL 同时兼容 SQLite/PostgreSQL。
- 无 schema 变更、无新表。

## 3. 新增/更新的测试

`cargo test --lib`：**136 passed**（基线 123，净增 13；无下降）。

- checkpoint：满 batch、时间边界、媒体字节边界、相册边界（`telegram::backup::tests`）。
- pending：interval 判断、墙钟预算、已有 `.part` 优先排序、limit 后再排序。
- attempt：无进展 +1、有进展不 +1（refresh 重试不误增）、part 增长判定。
- 容量：512 MiB 低于/刚好/高于底线、64 GiB 预算刚好/超出、`free=None`、0 关闭。
- reconcile：unlimited 下显式放行清 4,400 类历史 oversize；默认不放行但 filtered 仍清；有限上限保留真超限；MIME 过滤；幂等第二次 pass；metadata-only 不改写。
- 磁盘/网络均离线：容量为纯函数测试；reconcile 用 SQLite `:memory:`；无真实 Telegram 登录/下载。

## 4. 验证

```text
cargo fmt --check                     # pass
cargo clippy --all-targets -- -D warnings  # pass
cargo test --lib                      # 136 passed
```

未运行真实 Telegram 全量、未部署、未重启生产、未写生产 DB。

## 5. 未做项 / 需要产品决策

1. **12–16 TiB backlog 的最终容量决策**：本 guard 只保证不写满、不越预算，不承诺 90,238 个媒体在现有 13T 盘上能全部完成。需要扩容/缩小日期或类型范围/提高代理吞吐。
2. **日期范围 guard**：未实现按日期窗口跳过媒体；当前只有磁盘/每轮预算/大小/类型过滤。若需要“只补 2024 以后”，应新增明确配置并在 DB/metadata 记录策略。
3. **单文件超时粒度**：pending drain 的 300s 墙钟预算在文件之间检查；单个大文件仍可能跑满其自身下载时间（`DOWNLOAD_TIMEOUT_SECONDS` 仍是每 chunk 上限）。如需硬切单个文件，可后续加 outer timeout。
4. **生产 soak**：需要在 NAS 上用同一只读脚本观察 60 分钟，确认 checkpoint 出现、pending drain 有进展、容量 guard 不被误触；本轮按约束未跑真实全量。
5. **`MEDIA_ALLOW_OVERSIZE=true`** 的生产启用时机：必须显式决定 863 GB 是否可接受；默认保持关闭。

## 6. 给编排者的 merge 说明

- 分支 `backup-fix`；改动文件：
  - `src/telegram/backup.rs`（checkpoint/pending 调度）
  - `src/telegram/media.rs`（容量 guard、reconcile、attempt、pending 优先级）
  - `src/telegram/listener.rs`（guard 重置）
  - `src/telegram/store.rs`（`MediaRow.freshly_downloaded` 非 DB 字段）
  - `src/config.rs`（新 env）
  - `Cargo.toml`/`Cargo.lock`（新增 `libc` 直接依赖）
  - `docs/rust/OPERATIONS.md`（默认值与运维说明）
- 与 round3 的 `src/web/public.rs` 无重叠；无 DB schema、无迁移、无前端改动。
- 建议合并顺序：先合 round3 public.rs，再合本分支；`cargo fmt/clippy/test` 在合并后重跑一次。
- 生产启用建议：先保持 `MEDIA_ALLOW_OVERSIZE=false`、`MEDIA_RUN_BUDGET_GB=64`、`MEDIA_DISK_RESERVE_MB=512`；观察 `Batch checkpoint`/`Pending media drain paused`/`Media downloads paused` 日志和 `sync_status` 是否按分钟级推进。
