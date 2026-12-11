# Viewer 可见范围过滤

- 分支：`backup-media-first`（基于 `rust-only-v1@aa858c8`）
- 范围：只改 viewer 的读取结果与前端显示；不删数据、不重下媒体、不重扫消息、不触发下载、不改 schema，也不改 `/api/folders` 返回或备份同步逻辑。
- 目标：在媒体严格优先回填期间，让消息列表不再出现“消息已到 2026、媒体还停在 2022”的视觉断层；读者可随时用开关恢复全部消息。

## 1. 隐藏媒体待补录的消息

### 1.1 语义

开关打开时，消息 `m` 被隐藏当且仅当它至少有一条**可行动 pending 媒体行**：

- `downloaded = 0`
- `skip_reason IS NULL`（`oversize` / `filtered` 等明确不再下载的行保留消息）
- `COALESCE(download_attempts, 0) < MEDIA_MAX_DOWNLOAD_ATTEMPTS`（达到生命周期上限的行已终态）
- `type` 不属于 metadata-only（`contact/geo/poll/venue/dice/invoice/story/giveaway/giveaway_results/geo_live/game/unsupported`）

这与 `src/telegram/media.rs` 的 `media_row_blocks_cursor` 逐项等价，metadata-only 列表直接复用 `telegram::media::METADATA_ONLY`，不另维护一份。保留：

- 没有任何 media 行的纯文本消息；
- 所有 media 行 `downloaded=1` 的消息；
- 所有 media 行都有 `skip_reason` 的消息；
- 所有 media 行都是 metadata-only 的消息；
- 多媒体消息只有在**每一条** media 行都终态时才出现。

### 1.2 SQL

`src/web/public.rs` 的 `actionable_pending_media_predicate` / `pending_media_message_filter` 生成：

```sql
NOT EXISTS (
  SELECT 1
  FROM media md
  WHERE md.account_id = m.account_id
    AND md.chat_id = m.chat_id
    AND md.message_id = m.id
    AND md.downloaded = 0
    AND md.skip_reason IS NULL
    AND COALESCE(md.download_attempts, 0) < ?
    AND COALESCE(md.type, '') NOT IN (?, ?, ...)
)
```

尝试上限来自 `state.cfg.max_media_download_attempts`，metadata-only 类型来自常量；两者都通过 `Bind` 传入，用户输入不进入 SQL 文本。这个子句加在 `message_page_filters`（普通分页、before/after 游标）和 `chat_count_filters`（搜索计数、非 FTS 计数）里；FTS 搜索的消息侧和 transcript 侧共用同一 `filter_sql`，所以搜索分页与 `/messages/search-count` 也使用同一条件。

### 1.3 默认值

- API 默认**关闭**：不传 `hide_pending_media` 的客户端行为完全不变。
- Viewer 默认**开启**：localStorage 键 `viewerHidePendingMedia`，没有值时视为开；显式 `0` 才是关。开关用 `1`/`0` 写入，而不是删除键，否则“关”会退回默认的“开”。
- 每个浏览器独立，不影响其他客户端或生产数据。

### 1.4 前端行为

- 请求参数统一为 `hide_pending_media=1`；只由当前浏览器的 `hidePendingMedia` 决定。
- 加在普通消息页、向前/向后分页、初始窗口预取、3 秒新消息轮询、聊天内搜索命中分页、搜索命中计数。
- 显式定位请求（置顶跳转、通知/日期/媒体跳转的 `loadMessagesAroundId`、`after_id&limit=1` 单条探测）**不加**该参数：跳到一条具体消息时应该看得到它，即使它的媒体还在补录。
- 当响应带 `X-Viewer-Pending-Media-Hidden: 1`，消息区上方显示一条轻提示：“部分消息因媒体待补录而隐藏”，并提供“显示全部消息”按钮。该头只表示当前聊天至少还有一条被隐藏的行，**不携带数量**；前端不显示 N。
- 切换开关会就地重建当前时间线：清空 `messages`、`resetMessagePagination()`、重新拉第一页，保留当前聊天、topic、deleted/edited 过滤，然后重新挂载滚动观察器。不需要手动刷新整页。
- 已在聊天搜索结果面板中的旧命中列表不会自动重排，下一次搜索/翻页会使用新参数；时间线本身立即生效（见已知限制）。

### 1.5 性能与索引

现有索引足够，没有加 schema 或迁移：

- SQLite：`idx_media_gallery (chat_id, downloaded, message_id, id)`。对每条消息的 correlated `NOT EXISTS`，计划为 `SEARCH md USING INDEX idx_media_gallery (chat_id=? AND downloaded=? AND message_id=?)`；`account_id` 留在表上过滤。消息外层仍走 `idx_messages_chat_date_desc`，排序不变。
- PostgreSQL：同形状的 `idx_media_gallery` 可用；`idx_media_downloaded (chat_id, downloaded)` 也可用于提示头的一次 `LIMIT 1` 探测。
- 提示头的查询只查 `media`，条件含 `chat_id`、`downloaded`、`message_id IS NOT NULL`，命中 `idx_media_downloaded` 后 `LIMIT 1` 即停，不随 pending 总量线性增长。
- 每次开启过滤的分页会额外做一次 `NOT EXISTS` 索引探测/消息；对单聊天 50 行页面是可接受的。没有对 144k 媒体做全表扫描。

### 1.6 已知限制

- **分页缺口**：过滤后的 `LIMIT` 页面会跳过隐藏行，读者看到的消息 id 不连续；“向前取更旧”的游标是最后一条**可见**行，隐藏的中间行不会重新出现，直到关掉开关。这是可见范围过滤的预期行为。
- **显式跳转不过滤**：置顶/通知/日期/媒体跳转仍展示目标消息及其邻域，可能出现个别待补录媒体行；继续向两侧滚动后恢复过滤。
- **搜索面板的旧结果**：聊天搜索面板已加载的命中列表不随开关立即重排；下一次搜索/翻页使用新参数。时间线、计数接口和搜索分页已同时过滤。
- **无准确隐藏数量**：只提供“有隐藏”标志，不计算 N，避免每页多一次扫描，也不伪造数字。
- **深链/分享链接**：链接按消息 id 打开，仍然可达；被过滤只影响列表，不影响消息本身。
- **没有后端默认值**：直接调用 API 的其他客户端默认看到全部消息。

### 1.7 切换与回滚

- 读者：设置菜单“隐藏媒体待补录的消息”开关，或消息上方“显示全部消息”。
- 运维回滚：删除前端请求参数即可恢复旧行为；后端参数缺省即为关闭。若要把默认改为“关”，只改 `readHidePendingMedia` 的默认返回；若要把 API 默认改为“开”，需改 `MessagesQuery` 的解析默认值并同步前端。
- 数据层没有写入，因此无需回滚 SQL。

### 1.8 实时消息与通知

- WebSocket 的 `new_message` 帧只带一条裸消息行（通知用的截断文本、没有完整的 media 状态），因此客户端无法判断这条新消息是否仍有可行动 pending 媒体。
- 隐藏模式开启时，`new_message` **不直接 `upsertMessages`，也不增加 `unseenMessageCount`**；交给已经带 `hide_pending_media=1` 的 3 秒轮询 `checkForNewMessages()`，由服务端过滤结果决定是否显示。这样不会把一条仍待补录媒体的消息插回列表，也不会出现“N 条新消息”徽标但找不到对应消息。
- 桌面通知不经过这个消息列表判断：`showNotification` / 通知权限分支保留，隐藏模式只影响列表渲染，通知仍然送达。
- 代价是实时行进入列表最多延迟约 3 秒（下一次轮询）；即使媒体的文件其实已经下载，也同样走轮询。
- `edit`、`delete`、`reaction`、`transcript`、`pin` 等非新消息分支不受影响：它们只更新已显示的行或重新加载置顶列表，不会插入新消息。

### 1.9 未做

- 不做“媒体补录进度条”或按日期分段跳过；
- 不计算/展示隐藏数量；
- 不改变 `/api/folders`、`/api/chats`、`/pinned` 等其它接口；
- 不给聊天搜索面板的旧命中做自动重排。

## 2. 隐藏 `Unread` 文件夹

### 2.1 原因

生产 `chat_folders` 中有 `Unread`。它是 Telegram 的动态未读分组；归档不会推进未读状态，因此它只会误导读者。数据不删除、不修改，只在 viewer 的 tab 行隐藏。

### 2.2 匹配规则

`web/templates/index.html` 的 `loadFolders` 在 `/api/folders` 返回后做显示层过滤：

- 常量 `HIDDEN_FOLDER_TITLES = ['unread']`；
- 比较前 `trim()` 并 `toLowerCase()`，要求**完整标题相等**，不做子串匹配；
- 因此只匹配 `Unread`（含大小写/首尾空格变体），不会误伤 `S`、`Bot`、`av`、`Personal`、`Pic`、`一键加入私密群`、`ACG`、`妹团严选`；
- 后端 `/api/folders`、数据库、同步逻辑均未改动。

### 2.3 导航回退

- `loadFolders` 过滤后，如果当前 `navStack` 的 `folderId` 不在可见集合中，重置到 `{ type: 'chatList', filter: 'all' }` 并重新加载聊天列表；
- `selectFolder` 对不存在或隐藏的 folderId 直接回退到 `所有聊天`；
- `activeTab` 只有在 `folders` 中实际存在该 id 时才返回 `folder_${id}`，否则返回 `all`，避免出现选中一个不存在 tab 的空状态；
- 文件夹 tab 行只渲染过滤后的 `folders`；全部被隐藏时该行自然消失，`所有聊天` 仍是可用入口。

### 2.4 恢复方法

把 `HIDDEN_FOLDER_TITLES` 改回 `[]`（或移除 `'unread'`）即可恢复显示。该常量集中在 `loadFolders` 旁的注释里，是唯一需要改的位置。

### 2.5 已知限制

- 这是纯前端显示偏好；其他客户端/API 仍能看到并使用 `Unread`。
- 如果未来新增同名（trim 后大小写不敏感相等）文件夹，也会一并隐藏；这是有意的精确标题规则。
- 文件夹重命名后是否隐藏取决于新标题是否仍在常量列表中。

## 3. 验证

- `cargo fmt --check`：通过。
- `cargo clippy --all-targets -- -D warnings`：通过。
- `cargo test --lib`：175 通过（基线 170 + 新增 5 个媒体过滤测试）。
- 新增 Rust 单测覆盖：开关关闭时不过滤；开启时只隐藏可行动 pending；download/skip/metadata-only/attempt 上限保留；多媒体任意一条可行动即隐藏；SQL 占位符与 Bind 一一对应、尝试上限和类型列表均为绑定值。
- 前端：提取 `web/templates/index.html` 内嵌脚本逐块 `node --check`，4 块全部通过；金样 `tests/http-cases/http/01-index.body` 已按渲染规则更新。
- 未启动真实 Telegram 下载；数据库测试使用内存 SQLite fixture。
