# 播放器中央按钮 — 不遮挡对齐（player-ui）

## 结论

播放中**不再绘制中央暂停键**。中央大按钮只在以下状态出现：

- 暂停（含单击画面暂停、底栏暂停）；
- 播放结束；
- 自动播放被浏览器拒绝（`play()` 的 Promise 被拒绝）；
- 首帧尚未开始播放。

且仅在底部控制条可见时出现；控制条自动隐藏后，居中也隐藏。

隐藏时同时具备：

- `.is-hidden`（`opacity: 0`、`pointer-events: none`）；
- `inert`（不可聚焦）；
- `aria-hidden="true"`；
- 点击中央播放键恢复播放后，焦点回到 `video-stage`，不会留在隐形按钮上。

中央按钮从 76 px 缩小到 **64 px**（图标 28 px，贴近 Android 的 64 dp / 28 px）。暂停操作由底部控制条和“单击视频”承担；单击暂停后中央播放键出现。

## 官方核实与差异

源码：`DrKLO/Telegram` master `4a0740dc2a41e53bbb563eee9dafdcf3999bb8d7`，

`TMessagesProj/src/main/java/org/telegram/ui/PhotoViewer.java`：

- `PhotoProgressView` 本身是 `dp(64)`，图标 `PlayPauseDrawable(28)`（2553、2576 行）。
- 播放开始时 viewer 设置 `PROGRESS_PAUSE`；若视频自动播放且控制条可见，中心按钮初始 alpha 为 0；手动播放或控制条隐藏时 alpha 为 1（10357–10361 行）。
- 暂停/结束切到 `PROGRESS_PLAY` 全 alpha（10365–10368 行）。
- 播放中控制条显隐会同步淡入/淡出中央暂停键（13536–13539 行）。

因此：**官方 Android 在部分情形下确实会在播放中显示 64 dp 中央暂停键**。但用户明确反馈它极大遮挡画面，本实现按用户要求改为“播放中始终隐藏”，这是与官方的有意差异，不是遗漏。证据摘录见 `sources/PhotoViewer-centre.txt`。

## 实现（仅前端）

文件：`web/templates/index.html`

- `lightboxVideoCenterHidden` 改为：
  `playing || error || loading || !controlsVisible`。
- 中央按钮只保留“播放”图标和 `Play` 标签，不再有播放中的暂停图标。
- 64 px 直径（原 76 px），图标 28 px。
- 新增 `watch`：居中隐藏时若焦点仍在中央按钮，转回视频舞台。
- 未改 Rust 后端、API、搜索/stats/backup、i18n key，也未新增 i18n key。
- 双击 ±10s、最后 10s/前 1s 守卫、中间不 seek 的逻辑未改动。

## 验证

私有 Rust viewer（`TA_ASSETS_DIR=$PWD/web`，私有 DB 副本），fixture 含 120 s 与
5 s 视频；桌面 1280×800、移动 390×844（`hasTouch`）。下载/UX 与 smoke 用
127.0.0.1:8942（download-ux 私有 DB），播放器回归用 127.0.0.1:8943（视频 fixture）。

| 验证 | 结果 |
|---|---|
| `cargo fmt --check` | PASS |
| `cargo clippy --all-targets -- -D warnings` | PASS |
| `cargo test --lib` | **155 passed** |
| `tests/browser/player-center.mjs` 中央按钮回归 | **90/90 PASS** |
| `tmp/player-ui/test-doubletap-rust.js` 既有双击回归 | **51/51 PASS** |
| download-ux 私有回归（下载按钮/状态/轮询/相册占位） | **9/9 PASS** |
| `tests/browser/smoke.mjs` | **10/10 PASS** |
| HTTP 回放（更新 `01-index.body` 后） | **37/37 PASS** |
| 无 pageerror / 无意外 console error | PASS（fixture 404/abort 除外） |

关键覆盖：

- 播放中中央 `is-hidden`、`inert`、`aria-hidden=true`、opacity 0；中心点命中的是
  `video`，不是按钮（不拦截画面）。
- 单击视频暂停 → 中央播放键出现；点击可恢复；底栏暂停/播放同样正常。
- 双击左/右 ±10s 仍生效；第二击后 60 ms 采样中央仍隐藏且 opacity 0，无闪现。
- 最后 10s 右双击保持 115s 附近、前 1s 左双击保持约 0.5s、中间不 seek。
- 播放 3.3s 后底栏自动隐藏，中央仍隐藏；暂停后等待 3.3s 底栏和中央播放键都保持。
- 首帧 0s 暂停、播完结束、注入 `play()` 拒绝模拟自动播放被阻止：均显示中央播放键，
  阻塞提示可见。
- 移动端中央按钮 64 px、可点击；按钮矩形 bottom=454，底栏 top=790，字幕 top≈692，
  不重叠。
- 恢复播放后焦点在 `video-stage`，隐形按钮不可聚焦。

截图：

- `screenshots/before-desktop-playing.png` / `after-desktop-playing.png`
- `screenshots/before-desktop-paused.png` / `after-desktop-paused.png`
- `screenshots/before-mobile-playing.png` / `after-mobile-playing.png`
- `screenshots/before-mobile-paused.png` / `after-mobile-paused.png`

## 模板与 HTTP body（rebase 后）

- 模板：`1,536,674` bytes
- 真实 viewer `/` 响应：`1,536,609` bytes
- 更新后的 `tests/http-cases/http/01-index.body`：`1,536,609` bytes
- 差值 65 bytes = 3 个 serve-time 占位符（两个 theme 为空、一个 media-open JSON）。
- body 由合并后的 debug viewer（`TA_ASSETS_DIR=$PWD/web`）`GET /` 的 200
  `text/html` 响应直接覆盖，不是手算；HTTP 回放复验 37/37。

## 合并说明（rebase 到 download-ux）

- 分支 `player-ui`，已 rebase 到 `download-ux@fb9af69`（`feat(viewer): on-demand
  media download UX with queued requests`）；rebase 前为 `0791067` + 本分支
  中央按钮提交。
- `git rebase download-ux` **没有产生文本冲突**：download-ux 的 499 行模板改动
  （下载按钮/状态/轮询/相册占位）与中央按钮的三个 hunk（CSS 2763 左右、模板
  10815 左右、computed 12943 左右）不相邻，Git 自动合并。
- 未做整文件覆盖。`git diff fb9af69..HEAD -- web/templates/index.html` 只有
  中央按钮的 30 行改动，证明 download-ux 的下载 UX 全部保留；播放器回归与
  download-ux 9/9 也在同一合并树上通过。
- `01-index.body` 已用合并后真实 viewer 的 `/` 响应重新抓取。若以后再有模板改动
  （包括合并其他分支），仍需按同样方式重抓 body，否则 HTTP 回放首页 case 会失败。
- 截图 after 组已在合并后的树上重新采集覆盖；before 组仍为基线。
- download-ux 私有回归使用其 fixture 的私有 DB 副本（非生产）；为复现预测试状态，
  仅在本分支私有副本中把 `.part` mtime 调新、恢复一个 error 和一个 queued 请求，
  未触碰 download-ux worktree 或生产数据。
- `tests/browser/node_modules` 是本地临时符号链接，已删除、未提交；按 README
  `npm install` 后可运行 `player-center.mjs`。
- 本提交范围：`web/templates/index.html`、`tests/browser/player-center.mjs`、
  `tests/browser/README.md`、`tests/browser/package.json`、
  `tests/http-cases/http/01-index.body`、`docs/rust/player-ui/`。
- 未部署、未 push、未改主工作树。
