# 未下载媒体下载 UX（P0 + P1）实现报告

- 分支：`download-ux`
- worktree：`/home/hsy/.local/share/opencode/worktree/95311e/download-ux`
- 基线：`rust-only-v1@cd1f5cd` → `0791067`（round3 + backup-fix）→ `df3f267`（player-ui）。生产缺陷修复提交见分支 HEAD。
- 日期：2026-12-10
- 范围：viewer 前端、`src/web/media_routes.rs`、`src/web/state.rs`、`src/telegram/backup.rs`、`src/scheduler.rs`、新模块 `src/media_requests.rs`；`src/telegram/media.rs` 仅新增 `reset_media_capacity_pause()`。未改 `src/web/public.rs`，未改 schema/Alembic，未部署，未 push，未触碰生产 DB/媒体。

## 1. 结论

| 项 | 状态 | 说明 |
|---|---|---|
| P0 按钮 / 大小 / 状态 / 进度 / 轮询 / i18n | **完成** | 图片/视频 48px、文件 44px、视频角标 24px；移动端 390×844 实测 48px 可点；四语言。 |
| P0 只读状态路由 | **完成** | 单条 + 批量；`stat(.part)`；无 `file_name` 时 `indeterminate`，不伪造进度；只读，不写 `.part`/不 rename/不 delete。 |
| P1 点击请求 `/download` | **完成（viewer 侧）** | `202` 幂等入队；每请求一行 `app_settings`；10/分钟/用户；100/账号；`oversize` 逐条二次确认；磁盘 guard。 |
| P1 backup 消费 | **代码完成，真实 Telegram 未在本分支验证** | **启动顺序固定**：每轮 `backup_account` 先处理最多 4 个显式请求（`startup_media_steps` 单测），再跑 `Running bounded pending media drain before the sweep`；album/batch `flush_and_checkpoint` 之后、interval pending drain 之前继续插队；sweep 后 pending drain 之前再处理最多 10 个。scheduler 空闲 worker（7s、`backup_lock`）只清 pause latch、不清 run budget。开下前补元数据、不提前写 `file_path`；成功删请求、失败写 error；容量 pause 时请求回到 queued。受“不要下载真实 Telegram 媒体”约束，live 下载链路需 staging 一次验证。 |
| P2 边下边播 | **未做** | 按要求不做增长 `.part` Range/流式播放。 |
| 一键下载全部 / 自动放行 4,400 oversize | **未做，也刻意不做** | 只能逐条确认；没有批量请求入口。 |

## 2. 容量 guard（按最新纠正）

- `MEDIA_DISK_RESERVE_MB=512`（默认 **512 MiB** 硬底线）。viewer 的 `MediaSpaceGuard::from_config` 直接读 backup-fix 的 `Config::media_disk_reserve_bytes()`/`media_run_budget_bytes()`，**没有第二套 env 默认值**；空间 `<= 512 MiB` 时：
  - `GET .../download-status` 把原本 `idle`/`queued` 的待下载项报为 `waiting_space`；已有 `.part` 的活跃下载仍报 `downloading`；`error` 仍保留，供重试。
  - `POST .../download` 在写任何 `app_settings` 行之前返回 `409 {"code":"disk_space","state":"waiting_space",...}`，不会排队绕过 guard。
  - 前端显示 `Waiting for space`、按钮 disabled；下一次 2s 轮询在空间恢复后回到 `idle`/可点。
- `MEDIA_RUN_BUDGET_GB=64` 每轮预算：viewer 在状态/拒绝响应中暴露 `run_budget_bytes`，但**不**估算 backup 当前 run 的剩余预算；由 backup 消费端执行（`media_capacity_stop`）。viewer 只硬拦 512 MiB 底线。
- 跨分支契约已收敛：guard 阈值只在 `src/config.rs` 定义一次，viewer 通过 `MediaSpaceGuard::from_config` 复用；backup-fix 的 `media_capacity_stop` 仍在下载函数内部执行 run budget/latch。
- 4,400 条历史 `skip_reason='oversize'` 默认仍不进入 pending drain。P1 仅在单条请求且 `confirm=oversize` 时传 `force=true`，backup 对该请求把 size cap 临时置 0；不存在“批量放行”。

## 3. API

### 3.1 只读状态

- `GET /media/{chat_ref}/{media_key}/download-status`
- `GET /api/chats/{chat_ref}/media/download-status?keys=a,b,c`（最多 100 个，去重，跳过 `v*` 版本 key）
- 认证：`AuthUser`；`no_download` → 403；chat entitlement 复用 `resolve_chat`/`entitled_media_row`。
- 响应字段：
  - `state`：`idle | queued | downloading | waiting_space | error | done`
  - `total`：`media.file_size`（NULL 时回退请求里已解析的 size；仍无则 `null`）
  - `available`：`stat(<target>.part).len()`，不存在为 `null`
  - `percent`：0–100，未知为 `null`
  - `error`：失败请求的错误文本
  - `file_name`、`skip_reason`、`requested`、`requested_at`
  - `indeterminate`：`total` 未知
  - `stale`：`.part` mtime > 120s 且非活跃
  - `space_ok`、`url`（仅 done 且 `file_path` 存在时）
  - 批量响应另有顶层 `space: {space_ok, free_bytes, reserve_bytes, run_budget_bytes}`
- `Cache-Control: no-store`；不返回绝对路径；不写任何文件。
- `.part` 路径：优先用 `media.file_path` 的媒体相对路径，否则 `<media_path>/<chat_id>/<file_name>.part`；`file_name` 含 `/`、`\`、`..` 或 NUL 时拒绝。
- 无 `file_name` 的 21 条生产 pending 只能显示 `indeterminate`/大小未知，不会伪造路径或百分比。

### 3.2 请求下载

- `POST /media/{chat_ref}/{media_key}/download[?confirm=oversize]`
- 认证/entitlement 同上；`DOWNLOAD_MEDIA=false` → 409；metadata-only → 409；已下载 → 200 `done`。
- 幂等：key `media_request:<account_id>:<chat_id>:<message_id>:<type>`；同一媒体重复点击只刷新 `updated_at`/`requested_at`，不重复排队。
- 新请求返回 `202 {"state":"queued","key":...,"requested_at":...}`；已有 `downloading` 返回 200 当前状态。
- `skip_reason='oversize'` 或 `file_size > max_media_size_bytes()`：无 `confirm=oversize` 返回 409 `code=oversize_confirm`；确认后请求 JSON 含 `force=true`。
- 限流：10 次/分钟/用户名（内存窗口，429 + `Retry-After`）；队列上限：100/账号；满时 429。
- 写入前检查 512 MiB guard；不足返回 409 `disk_space`，不写请求行。
- 请求 JSON 不含 `file_path`，只有 account/chat/message/type/size/name/requested_by/force/state。

## 4. Backup 消费

- `src/telegram/backup.rs`
  - pass 内：`backup_chat` 每批 commit/checkpoint 边界查询本 chat 请求并消费（最多 4 个），长 sweep 不必等结束。
  - pass 后、pending drain 前：再消费最多 10 个显式请求。
  - `process_media_requests_for_account`：按 chat 分组，`get_messages` 取回；`describe` 校验类型；`filename_for` 解析文件名；**先写** `file_name/file_size/mime/width/height/duration/telegram_file_id`，不写 `file_path`；`download_attempts=0`；状态置 `downloading`；调用现有 `download_for_message_with_peer`。
  - 成功：`upsert_media`，删除请求行；状态路由从 DB 看到 done。
  - 容量 pause：请求行回到 `queued`（不写 error、不扣 attempt），下个 worker batch 重新探测磁盘/预算。
  - 其他失败：`upsert_media`（保留旧文件/路径），请求行写 `state=error` + 截断错误；用户可再次点击（POST 重置 queued）。
  - 元数据更新同时兼容两种媒体 id 形状：`{chat}_{message}_{type}` 和 `{account}_{chat}_{message}_{type}`。
- `src/scheduler.rs`
  - 新增 7s 空闲 worker；先查共享队列，只有存在 queued 且 `backup_lock` 可用时才开 Telegram 连接；处理 3 个/轮后关闭。
  - 每个 worker batch 只清 `MEDIA_CAPACITY_PAUSED` latch（`reset_media_capacity_pause`），**不重置** `MEDIA_RUN_BYTES`，所以 64 GiB run budget 仍由 backup-fix 的 guard 执行。
  - 生产缺陷修：`startup_media_steps` 强制 Requests 在 PendingDrain 之前；pre-sweep request pass 限制 4 个；`process_media_requests_for_account` 在 guard 已 latch 时不发 Telegram 调用，只把请求留 queued；日志 `Processing {n} media request(s) before pending drain`，每个文件记录 done/error/paused 结果。
  - 与 initial/scheduled pass 共用 `backup_lock`，不会并发开 session；与 album/batch checkpoint 的请求插入互斥串行。
- `src/media_requests.rs`
  - 请求 key/JSON 解析、`queued` SQL 过滤（避免旧 error 行在 limit 前饿死 queued）、`count`/`prune_old_errors`、`MediaSpaceGuard`。
- 未做取消/Stop downloading：backup 无 cooperative cancel，未强行提供假的停止按钮；i18n key 已预置。

## 5. 前端

- `web/templates/index.html`
  - 未下载图片/视频：48px 圆形下载按钮；文件行右侧 44px；视频左上 24px 角标；移动端 390×844 实测按钮 48px、角标 24px。
  - 状态机：`Tap to download` / `Download anyway` / `Queued` / `Waiting for backup`(stale) / `Downloading` + 径向进度与百分比 / `Download failed` + `Download again` / `Waiting for space` / done 后自动 patch 成真实 `<img>`/`<video>`。
  - 第二行保留 `size · status`；`file_size` NULL 显示 `Size unknown`。
  - 相册缺失 tile：整块可点（下载态）/disabled（filtered/hidden/missing），显示与主占位一致的状态。
  - 回退：`filtered`/`hidden`/`missing` 仍走原占位，不给下载按钮；`.mediaPlaceholder`、`album-missing` 原视觉保留。
  - 轮询：每 2s 一次 **批量** `/api/chats/{ref}/media/download-status`，最多 100 key；页面 hidden 不请求；消息列表不阻塞。done 时用状态返回的 `url` patch `media.url` 并重新渲染，不暴露 `file_path`。
  - `mediaReady(media) = file_path || url`：所有原 `file_path` 判定已改为兼容 url，done patch 后 bubble/lightbox/audio 正常。
- i18n（en/es/zh-hans/zh-hant）：`Tap to download`、`Stop downloading`（预置、未使用）、`Queued`、`Waiting for backup`、`Downloading`、`Download failed`、`Download again`、`Download anyway`、`Download anyway?`、`Size unknown`、`This media is over the download limit. Download anyway?`、`Download request failed`、`Download queued`、`Waiting for space`。

## 6. 验证

### 6.1 静态/单元

- `cargo fmt --check`：通过。
- `cargo clippy --all-targets -- -D warnings`：通过。
- `cargo test --lib`：**158 passed**（round3 125 + backup-fix 13 + download-ux 20；无下降）。
- 新增覆盖：
  - request key 往返/负 chat/`video_note`；JSON 无 `file_path`；upsert 幂等；account/chat 过滤；旧 error 行不饿死 queued；error 清理。
  - 512 MiB guard：等于底线等待、低于等待、+1 字节恢复、`None` fail-open、reserve=0 关闭；`run_budget_bytes`。
  - 状态：idle 无假进度、queued/indeterminate、活跃 `.part` 百分比/100% cap、stale `.part` 回 idle、error/done URL、低磁盘 `waiting_space` 但活跃下载/error 不覆盖、oversize 逐条确认。
  - `.part` 路径：正常/`/data` 绝对 file_path/拒绝 `../`、`sub/`、`sub\`。
  - backup 元数据：写 name/size/mime/尺寸/file id、`file_path` 仍 NULL、attempts 归零；二次调用 COALESCE 保留首个文件名。

### 6.2 私有 DB + 私有 viewer + 真实浏览器

- 私有 DB 副本：`/tmp/opencode/download-ux/align-data/backups/telegram_backup.db`（来自小 alignment archive 的复制，非生产）。人工加入 pending photo/video/document/oversize 行和 `2002/align-pending-video.mp4.part`（20 MiB / 100 MiB），不触发真实 Telegram。
- viewer：`127.0.0.1:8949`（894x），`MEDIA_DISK_RESERVE_MB` 默认 512 与高值分别验证。
- 自定义 Playwright：**9/9**：
  - 活跃视频 20% 进度 + `20 MB / 100 MB` aria + 24px 角标 + 按钮 disabled；
  - 117 KB 文件 `Queued`、按钮 disabled；
  - 879 KB 文件 `Download failed`、amber disc、`Download again` → `Queued`；
  - 1.2 MB 图片 `Tap to download`、48px → 点击后 2s 轮询变 `Queued`；
  - 500 MB oversize：`Too large · Download anyway` → 确认对话框 → `Queued`；
  - 390×844：视频按钮 48px、角标 24px；
  - console/pageerror/failed/bad response 0。
- done patch 验证：把私有 DB 的 pending photo 改成 `downloaded=1` + 真实 file_path 后，下一次轮询把占位替换为 `<img src="/media/<ref>/2_photo">`，naturalWidth>0，占位消失。
- guard 拒绝（viewer `MEDIA_DISK_RESERVE_MB=999999`）：
  - 单条/批量状态：idle/queued → `waiting_space`；活跃 20% `.part` 仍 `downloading`；error 仍 `error`；
  - POST 返回 `409 code=disk_space`，`app_settings` 无新行；
  - 浏览器：`Photo 1.2 MB · Waiting for space`、按钮 disabled、2.5s 内 0 个 POST、0 console error。
- guard 恢复（viewer 默认 512 MiB，宿主剩余 >512 MiB）：同一状态回到 `idle`、`space_ok=true`，POST 返回 `202`。
- 官方 smoke（`tests_browser/smoke.mjs`，真实 `/` 响应）：**10/10**，1 个预期 WebSocket 401、1 个预期 export abort。

### 6.3 HTTP replay

- 真实 `/` 响应 `tests/http-cases/http/01-index.body`：**1,536,609 bytes**（模板 1,536,674，差 65 个配置占位符；player-ui 合入后重抓，df3f267 自带 fixture 已一致）。
- `rust-anything app replay . --build scripts/replay-viewer.sh`：**37/37 passed, 0 failures**（无新增 fixture 漂移；本地未复现“已知 2 个”漂移）。
- 未改 `src/web/public.rs` 搜索/index；只更新 index body 与模板产物。

## 7. 风险 / 未做 / merge 说明

1. **P1 live Telegram 未验证**：受“不要下载真实 Telegram 媒体”约束，`process_media_requests_for_account` 的真实 `get_messages`/下载/flood/失败路径未在本分支跑过。建议 merge 前在 staging 用私有测试账号、单个小文件做一次端到端：点击 → queued → downloading → done/error；并验证 worker 与 scheduled pass 的 `backup_lock`。在此之前不要把 P1 当作生产已验证。
2. **guard 契约**：阈值只在 `src/config.rs`（backup-fix）定义；viewer 通过 `Config` 复用，不再有第二套默认。worker 只清 pause latch，run budget 不清零。
3. **媒体 id 形状**：Python archive 有 `{account}_{chat}_{message}_{type}` id，Rust downloader 写 `{chat}_{message}_{type}`。本实现元数据更新兼容两者，`entitled_media_row` 快路径改为 `ORDER BY downloaded DESC` 优先已下载行；首次显式下载仍可能留下旧形状的 pending 行（既有行为），未扩大到改主键/schema。
4. **无取消**：没有 Stop downloading 的真实动作；`stop/取消` i18n 已预置但不渲染假按钮。
5. **无批量下载**：没有“全部下载”按钮；4,400 条 oversize 仍默认跳过，逐条确认。
6. **媒体 Tab** 仍只列 `downloaded=1`；未改（避免扩大范围）。
7. **无完成通知**：仅 2s 轮询；未新增 `MediaDownloaded` WS 事件。
8. **`statvfs` 仅 Unix**：非 Unix/路径不可读时 `free_bytes=None` 且 guard fail-open；Docker/Linux 生产路径正常。`f_bavail` 是普通用户可用空间，符合 viewer uid=1000。
9. **`.part` 归属**：状态只按 DB `file_name`/`file_path` 推导；孤儿/错名 `.part` 不会误报（找不到就 `available=null`）。
10. **rebase/merge 冲突面**：`0791067` 时只有 `src/telegram/backup.rs` 内容冲突；已保留 backup-fix 的 `flush_and_checkpoint`/`maybe_drain_pending_media`/`run_pending_media_drain` 与 download-ux 的请求插入/消费。再次 rebase 到 `df3f267`（player-ui）时无冲突，player-ui 的模板/上传下载 UX 保留。`src/telegram/media.rs` 仅新增 `reset_media_capacity_pause()`；`src/web/public.rs` 未改，round3 搜索/缓存保留。无 Alembic/schema 变更。
11. **部署开关**：`DOWNLOAD_MEDIA=true` 才能 POST；guard 默认 512 MiB。若 staging 磁盘 <512 MiB，按钮会显示 Waiting for space——这是预期，不是 bug。

## 8. 复现命令

```bash
cd /home/hsy/.local/share/opencode/worktree/95311e/download-ux
git rebase rust-only-v1   # 0791067, round3 + backup-fix
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --lib

# private viewer + private DB (not production)
BACKUP_PATH=/tmp/opencode/download-ux/align-data/backups \
VIEWER_USERNAME=admin VIEWER_PASSWORD=testpass \
VIEWER_TIMEZONE=Europe/Madrid TA_ASSETS_DIR="$PWD/web" \
target/debug/telegram-archive viewer --host 127.0.0.1 --port 8949

# HTTP replay (fixture snapshot copied locally; tmp/ ignored)
rust-anything app replay . --build scripts/replay-viewer.sh
```

## 9. Rebase 与生产缺陷修复

- 起点：`download-ux@20aecf7`（基于 `cd1f5cd`）。
- 第一次 rebase：`rust-only-v1@0791067`（round3 + backup-fix）；唯一内容冲突 `src/telegram/backup.rs`，保留两者。
- 第二次 rebase：`rust-only-v1@df3f267`（player-ui）；`df3f267` 已在本分支历史之上，fast-forward，无冲突；player-ui 模板/上传下载 UX 保留。
- 生产缺陷：`backup_account` 的请求处理曾晚于 pre-sweep pending drain，导致 66 KB 请求在长 drain/FloodWait 期间等待。修复为 `startup_media_steps` 固定顺序：`Requests`（最多 4）→ `PendingDrain`；并保留 batch/album checkpoint 插队。
- 新增日志：`Processing {n} media request(s) before pending drain`，每个请求 `Media request done/error/paused for capacity`；容量已 latch 时不发 Telegram 调用，请求保持 queued。
- 验证：fmt/clippy 通过；`cargo test --lib` **158 passed**；HTTP replay 37/37；smoke 10/10；body 1,536,609/模板 1,536,674。

## 10. 参考

- `tmp/download-button/REPORT.md`（官方 Android 规格与可行性）
- `rust/BACKLOG.md` B4/B5/B6/B8（主工作树）
- Android `ChatMessageCell.java`、`MediaActionDrawable.java`、`OtherDocumentPlaceholderDrawable.java`
