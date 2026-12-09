# Rust 后续待办（2026-12-09）

> 本文是 2026-12-09 三个只读/实现子任务（同步顺序审计、未下载媒体可行性、播放器双击对齐）的收口文档。  
> 任务编号预留 **B1–B10**；当前 shell 的 `bd` CLI 不可用，暂未写入 beads，恢复后按编号登记。  
> 约束：不修改 Python 后端与 `tests/`；不做不兼容 schema 变更；不自动下载 4,400 条 oversize；不改生产数据路径。

## 0. 当前状态快照

- 生产 viewer：`telegram-archive-rust:9.13.0-rust7`（`7d29e197e24c`），仅 viewer；backup 仍 `9.13.0-rust6`（`a9b4f1724890`）。
- 数据路径：宿主机 `/data2/telegram-archive-data` → 容器 `/data`；容器内 `BACKUP_PATH=/data/backups`，**未改动**。
- viewer `/`：**1,509,079 bytes**；HTTP 回放 body 同字节；viewer ERROR 0。
- backup：initial pass 仍在跑，`sync_status.last_message_id=22,820`；消息表已到 118,928（2025-04-28），115,220 条消息 / 21,599 media / 17,130 已下载 / 4,469 未下载。
- 已完成：T22 双击 ±10 s（rust7）、T19 长聊天窗口、T20 相册几何、T21 自定义播放器、T18 缩略图限流、T17 SQLite 5×4。
- 回滚：`compose.yaml.rust7-pre.bak`（viewer 回 rust6）、`compose.yaml.rust6-pre.bak`（回 rust5）。

## 1. P0：数据正确性 / 同步

### B1 Rust 补齐 `reconcile_media_skip_reasons`

**问题**：4,469 条 `downloaded=0` 中 **4,400 条**是历史 `skip_reason='oversize'`（message_id 20..8,128，约 863 GB）。当前 `MAX_MEDIA_SIZE_MB=0`，本应可下，但 Rust 没有 Python 的 `reconcile_media_skip_reasons`；pending drain 与 verify 都硬过滤 `skip_reason IS NULL`，这些行永远不会被重试。

- Python 参考：`telegram_archive/telegram/adapter.py:6504-6575`，调用点 `telegram_backup.py:2832-2839`。
- Rust 现状：`rust/src/telegram/media.rs:1820-1823`（pending 过滤）、`:2212-2214`（verify 过滤）。
- 可操作项：在每轮 pending drain 前复刻 Python 清理逻辑；仅清理 `file_size <= 当前上限` 且条件已不成立的行；保留真正 oversize/filtered。
- 验收：
  - 4,400 行中符合当前配置的行被清 `skip_reason`，可进入 pending；
  - 真正超过 `MAX_MEDIA_SIZE_MB` 的行仍保留 skip；
  - 新增单测覆盖“清/不清”两类；`cargo test --lib` 不下降；
  - 生产只读复核 `skip_reason` 分布，不自动全下。
- 风险：863 GB；清理后必须配合 B6 的“逐项请求/确认”，**不要一键全放**。

### B2 查清 `sync_status` 游标回拨

**事实**：`sync_status.last_message_id=22,820`（2022-07-19），`chats.last_synced_message_id=118,928`（2025-04-28）；`last_sync_date`/`message_count` 与游标不匹配。正常 `store::update_sync_status`（`rust/src/db/store.rs:1225-1268`）只增不减，且会同时写日期/计数，因此回拨更像导入合并、直接 SQL 或人工重置；只读无法证明来源。

- 当前后果：initial pass 从 22,820 起重扫 92,900 条旧消息，内联下载 2022 年媒体；`ENABLE_LISTENER=false` 时新消息要等这轮完成。
- 验收：
  1. 用操作记录/审计日志确认回拨来源（导入包、merge、人工 SQL）；
  2. 明确目标：**恢复游标到 118,928** 还是**继续回填 22,820..118,928 的媒体**；
  3. 若恢复，先确认 92,706 条无 media 行的旧消息是否需要补媒体；恢复游标不会补它们；
  4. 形成一次可回滚的操作记录，禁止直接在生产库实验。
- 参考：`tmp/sync-order/REPORT.md` §2.1、§6。

### B3 新消息延迟 / listener 策略

**问题**：生产 `ENABLE_LISTENER=false`，initial/6h pass 串行；单 chat backlog 大时，新消息排在 92,900 条旧消息及其媒体之后。当前 chat 头就是 2025-04-28，暂无新消息；若 Telegram 侧重新活跃，延迟是数天到数周量级。

- 选项（需产品决策）：
  - 开启 listener（实时新消息 + 历史回填并行/抢占）；
  - 双游标：新消息游标与媒体回填游标分离；
  - 在 `backup_chat` 的 batch 边界优先抓最新一页，再回填旧页；
  - 降低单条大媒体对游标的阻塞（限制单文件大小/超时/异步队列）。
- 验收：新消息到达后可在可接受时间内（如 <5 分钟）入库；历史回填不丢；不引入第二个 flood 预算。
- 关联：B1、B6；不要与现有 `backup_lock` 并发开 Telegram client。

### B4 补齐 pending 媒体元数据

**问题**：4,421 条 pending 缺 `file_name`，21 条缺 `file_size`；没有这些字段无法推导 `.part` 路径，也无法显示准确大小/进度。

- 方案：backup 在开下前解析 Telegram message → `MediaInfo`，把 `file_name/file_size/mime/width/height/duration` 写回 `media` 行；**不要提前写 `file_path`**（否则 viewer 会生成不存在的 URL）。
- 验收：所有 actionable pending 行有 name/size；viewer 能拼出 `.part` 路径；不改 schema（现有列）。
- 依赖：B5 的进度 UI、B6 的请求下载。

## 2. P1：未下载媒体 UX

### B5 P0：下载按钮 + 大小 + 进度

**现状**：未下载媒体是静态占位（圆环 + 时钟 + `size · not downloaded yet`），没有按钮/动作；媒体 Tab 只列 `downloaded=1`。

- 目标（对齐 Android）：
  - 图片/视频 48dp 圆按钮，文件 44dp，视频角标 24dp；
  - 未下载：下载箭头；下载中：取消/径向进度；已下载：播放/文件图标；
  - 大小：`formatFileSize` 风格（MB 1 位小数、GB 2 位）；文件行 `size + ext`；
  - 进度：`loaded / total` 或百分比；1.5–2 s 轮询；
  - 文案：`Tap to download`、`Stop downloading`、`Download failed`、`Queued`（需 i18n 四语言）。
- 服务端：
  - 新增只读状态路由（如 `GET /media/{chat}/{media_key}/download-status`）：返回 `state/size/available/error`；
  - `available = stat(<target>.part).len()`；`total = media.file_size`；
  - 只读，不写 `.part`、不 rename、不删除；
  - 仅 48 条已有 `file_name` 的 pending 能完整进度，其余显示 `queued/indeterminate`，待 B4。
- 验收：桌面 + 移动触控；已下载/未下载/下载中/失败态；无 console/page error；不改变媒体 Tab 现有行为（除非单独决定）。
- 参考：`tmp/download-button/REPORT.md` §2、§3.1、§4.2。

### B6 P1：让 backup 优先下载

**现状**：没有 viewer→backup API/WS/轮询；backup 只在 6h 调度或长 sweep 内按 `(download_attempts,id)` 顺序下载。

- 推荐（无 schema）：`app_settings` 每请求一行：
  - key：`media_request:<account_id>:<chat_id>:<message_id>:<type>`；
  - value：JSON `{v,state,requested_at,requested_by,...}`；
  - viewer `POST /media/{chat}/{media_key}/download`（AuthUser + entitlement；不接受客户端 chat_id/file_path）；
  - `INSERT ... ON CONFLICT DO UPDATE`，同一媒体幂等；
  - 队列上限/速率限制；`skip_reason='oversize'` 需二次确认；
  - backup 在 pass 的 pending drain 前消费，并在 batch 边界（每 100 条）插队；空闲 worker 5–10 s 轮询，必须拿 `backup_lock`；
  - 开下前补元数据（B4）；成功写 `downloaded=1`，删除/短 TTL 请求；失败保留 error 供重试；
  - 可选 `MediaDownloaded` 通知，P0 先用轮询。
- 验收：
  - 空闲 backup：请求 <30 s 开始；
  - 正在 pass：batch 边界插队，最坏不超过当前 sweep；
  - 重复点击不重复排队；取消/失败/重试态正确；
  - 不并发写同一 `.part`；viewer 只读。
- 备选：共享 DB 请求表需 Alembic 045 + Rust schema + `ALEMBIC_HEAD` 升级；**不建议本轮**。内部 API/文件信号不推荐。

### B7 P2：边下边播（仅 faststart MP4）

**实测**：120 个 MP4 样本 **114 faststart**（moov 在前），6 个 moov 在尾（最大 moov@99.75%）；211 MB/224 MB `.part` 前缀可被 ffprobe/ffmpeg 读取。当前 `gated_file` 只按实际长度返回 Range，不能把增长中的 `.part` 当流。

- 目标（不要承诺官方同款）：
  - 新增增长文件路由：`total=media.file_size`，`available=stat(.part).len()`；
  - `Range` start > available 时等待/返回暂不可用（不能返回错误 total）；
  - 前端仅对 faststart + 支持 streaming 的视频开启“边下边播”；
  - moov 在尾、图片、文档：先下完再播放/打开；
  - 若要做官方级任意 seek，需要 moov 预取/稀疏 range 缓存，属更大工程。
- 验收：faststart MP4 从头渐进播放；seek 到未下载区间有明确等待/失败提示；moov 尾不误判；下载完成后无缝切换完整文件；图片/文档不出现播放入口。

### B8 格式化 / i18n / 媒体 Tab（小项）

- `formatBytes` 对齐 Android：MB 1 位小数、GB 2 位（当前 >=9.95 会取整）。
- 新增下载相关 i18n key（四语言）。
- 媒体 Tab 是否包含 pending：需产品决策；当前只查 `downloaded=1`。

## 3. P2：播放器剩余（非阻塞，B9）

- 倍速/画质选择、PiP、拖动预览缩略图、长按 Space 临时倍速、长按 2×。
- iOS 元素全屏回退 `webkitEnterFullscreen` 已有；真机需复验。
- 双击 ±10 s 已完成并上线 rust7；见 `tmp/player-doubletap/REPORT.md`。

## 4. 运维 / 安全（B10）

- **轮换泄露凭据**：Cloudflared tunnel token、AC 密码曾出现在进程命令行；移到受保护 env 文件并重启对应服务。
- **镜像一致性**：viewer rust7 / backup rust6 是有意为之（备份不依赖前端）；若希望统一，选择下载空窗重启 backup，勿在 initial pass 中随意重建。
- **观测**：backup 请求延迟、`.part` 增长、skip_reason 分布、viewer 下载状态路由耗时、ERROR/panic。
- **孤儿 `.part` 清理**与 rename/symlink 竞态：先只读盘点，再加 TTL/清理任务。
- 数据路径固定：`/data2/telegram-archive-data` → `/data`，不要改 compose volume。

## 5. 建议顺序

1. **Phase 0（数据正确性）**：B2 决策 + B1 reconcile + B4 元数据；先不动 4,400 条大文件。
2. **Phase 1（P0 UI）**：B5 按钮/大小/进度状态路由；先覆盖 48 条有 name 的 pending。
3. **Phase 2（优先下载）**：B6 `app_settings` 队列 + backup 插队；再做 4,400 条逐项确认。
4. **Phase 3（边下边播）**：B7 faststart 增长 Range；moov 尾先下完。
5. **并行**：B3 新消息策略、B8 小项、运维安全项。

## 6. 待用户决策

1. **游标**：恢复 `22,820 → 118,928`，还是继续重扫补媒体？（影响“到 now”的延迟）
2. **oversize**：4,400 条约 863 GB 是否逐项确认下载？是否放宽上限？
3. **新消息**：开启 listener，还是双游标/最新页优先？
4. **下载按钮**：点击即排队，还是先确认大小/流量？
5. **边下边播**：只做 faststart MP4 最小版，还是投入 moov 预取/稀疏缓存做官方级？

## 7. 证据索引

- `tmp/sync-order/REPORT.md`（同步顺序、游标、skip_reason、listener）
- `tmp/sync-order/evidence.md`
- `tmp/download-button/REPORT.md`（官方 Android 规格、进度/优先级/流式矩阵）
- `tmp/download-button/evidence/`
- `tmp/player-doubletap/REPORT.md`（双击 ±10 s）
- `tmp/orchestrator/integration-checklist.md`（rust6/rust7 部署与回滚）
- `rust/PLAN-ARCH-OPTIMIZATION.md`（T1–T22 状态）
