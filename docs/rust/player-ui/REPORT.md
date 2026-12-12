# 播放器中央按钮与双击 zoom — 对齐（player-ui）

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

### 视频双击 zoom（本轮补充）

视频中央（或任何无法 seek 的区域）双击切换 **3× / 1×**，缩放中心跟随双击点
（`transform-origin` 百分比按视频矩形计算）。播放状态不变。左右三分之一仍先走
±10s；能 seek 时不 zoom。控制条、中央按钮、caption、箭头固定在 stage，不随
`<video>` transform 缩放。切换上/下一媒体、关闭 lightbox 时复位。视频 zoom 的
最小版没有拖拽平移；图片原有的 pan/pinch/wheel 保留。

## 官方核实与差异

源码：`DrKLO/Telegram` master `4a0740dc2a41e53bbb563eee9dafdcf3999bb8d7`，

`TMessagesProj/src/main/java/org/telegram/ui/PhotoViewer.java`：

- `PhotoProgressView` 本身是 `dp(64)`，图标 `PlayPauseDrawable(28)`（2553、2576 行）。
- 播放开始时 viewer 设置 `PROGRESS_PAUSE`；若视频自动播放且控制条可见，中心按钮初始 alpha 为 0；手动播放或控制条隐藏时 alpha 为 1（10357–10361 行）。
- 暂停/结束切到 `PROGRESS_PLAY` 全 alpha（10365–10368 行）。
- 播放中控制条显隐会同步淡入/淡出中央暂停键（13536–13539 行）。

因此：**官方 Android 在部分情形下确实会在播放中显示 64 dp 中央暂停键**。但用户明确反馈它极大遮挡画面，本实现按用户要求改为“播放中始终隐藏”，这是与官方的有意差异，不是遗漏。证据摘录见 `sources/PhotoViewer-centre.txt`。

双击 zoom 的官方依据（`tmp/player-doubletap/sources/PhotoViewer.java`，21087–21180 行）：

- `canDoubleTapSeekVideo` 只在时长 >15 s、且非“最后 10 s 向右”时成立；
  前 1 s 向左会计算到负值，`apply=false`，但 `onDoubleTap` 仍 `return true`
  （消费这次双击，不落入 zoom）。
- `onDoubleTap` 先尝试视频左右 seek；`old == current`（中间）才继续走 zoom 分支。
- zoom 分支 `animateTo(3.0f, atx, aty, true)`：3×，并用点击坐标换算出
  `atx/aty` 作为缩放中心；再次双击 `animateTo(1.0f, 0, 0, true)` 复位。
- 当前实现用同样顺序：seek 能应用时只 seek；中间、短视频、最后 10 s、控制条隐藏
  时落到 3× zoom；单击动作继续被 300 ms 双击窗口取消。

## 实现（仅前端）

文件：`web/templates/index.html`

- `lightboxVideoCenterHidden` 改为：
  `playing || error || loading || !controlsVisible`。
- 中央按钮只保留“播放”图标和 `Play` 标签，不再有播放中的暂停图标。
- 64 px 直径（原 76 px），图标 28 px。
- 新增 `watch`：居中隐藏时若焦点仍在中央按钮，转回视频舞台。
- 未改 Rust 后端、API、搜索/stats/backup、i18n key，也未新增 i18n key。
- 左右 ±10s、最后 10s/前 1s 守卫保留；中间/无法 seek 从 no-op 改为 zoom。
- 图片双击 zoom 与视频统一为官方的 3×（原图片为 2×）；图片 pan/pinch/wheel 未动。
- `<video>` 新增 `:style="lightboxVideoStyle"`，transform 只作用于视频本身；
  stage 加 `overflow:hidden`，控制层/字幕/箭头仍是兄弟节点。
- `resetLightboxVideoState()` 复位 video zoom；该函数在切媒体和关闭时都会调用。

## 验证

私有 Rust viewer（`TA_ASSETS_DIR=$PWD/web`，私有 DB 副本），fixture 含 120 s 与
5 s 视频；桌面 1280×800、移动 390×844（`hasTouch`）。下载/UX 与 smoke 用
127.0.0.1:8942（download-ux 私有 DB），播放器回归用 127.0.0.1:8943（视频 fixture）。

| 验证 | 结果 |
|---|---|
| `cargo fmt --check` | PASS |
| `cargo clippy --all-targets -- -D warnings` | PASS |
| `cargo test --lib` | **158 passed** |
| `tests/browser/player-center.mjs` 中央按钮回归 | **90/90 PASS** |
| `tests/browser/video-zoom.mjs` 视频双击 zoom 回归 | **76/76 PASS** |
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
- 最后 10s 右双击不 +10s、前 1s 左双击保持约 0.5s；两种情况都不误 seek。
- 视频中间双击 3×、缩放中心跟随点击点、再双击 1×，播放进度继续前进。
- 短视频/最后 10s/控制条隐藏落到 3×；左右有效区域 seek 且保持 1×。
- 暂停时视频仍可 3×，中央播放键位置不变；点击恢复后仍在 zoom。
- 切上/下一媒体、关闭重开视频均回到 1×；图片双击仍 3×/1×。
- 移动端双击 3×、visualViewport 仍为 1（不触发页面缩放），controls/caption 尺寸不变。
- 3× 状态下水平滑动仍切到下一媒体，新打开的媒体从 1× 开始。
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
- `screenshots/after-desktop-video-zoom.png`
- `screenshots/after-desktop-video-zoom-reset.png`
- `screenshots/after-mobile-video-zoom.png`

## 模板与 HTTP body（rebase 后）

- 模板：`1,539,801` bytes
- 真实 viewer `/` 响应：`1,539,736` bytes
- 更新后的 `tests/http-cases/http/01-index.body`：`1,539,736` bytes
- 差值 65 bytes = 3 个 serve-time 占位符（两个 theme 为空、一个 media-open JSON）。
- body 由合并后的 debug viewer（`TA_ASSETS_DIR=$PWD/web`）`GET /` 的 200
  `text/html` 响应直接覆盖，不是手算；HTTP 回放复验 37/37。

## 合并说明（rebase 到 rust-only-v1）

- 分支 `player-ui`，本轮从 `df3f267` rebase 到 `rust-only-v1@22d501a`；
  `22d501a` 是 `df3f267` 的后代（download-ux priority 的 backup 修复），
  因此 rebase 是 fast-forward，没有重放/覆盖任何模板内容。
- 本分支仍保留 download-ux 的全部下载按钮/状态/轮询/相册占位；本轮新提交只改
  `web/templates/index.html`（中央按钮 + 视频双击 zoom）、新增浏览器回归、
  `01-index.body` 和本报告。`git diff 22d501a..HEAD -- web/templates/index.html`
  可逐行看到只有 zoom/中央按钮相关 hunk。
- 合并后的 `01-index.body` 已用合并后 debug viewer 的 200 `GET /` 响应重新抓取，
  不是手算；HTTP 回放复验 37/37。若以后再有模板改动（包括合并其他分支），仍需
  按同样方式重抓 body。
- 截图 after 组已在最终树上重新采集覆盖；before 组为中央按钮修复前基线，
  `after-desktop-video-zoom*`/`after-mobile-video-zoom` 为本轮 zoom 证据。
- download-ux 私有回归使用其 fixture 的私有 DB 副本（非生产）；为复现预测试状态，
  仅在本分支私有副本中把 `.part` mtime 调新、恢复一个 error 和一个 queued 请求，
  未触碰 download-ux worktree 或生产数据。
- `tests/browser/node_modules` 是本地临时符号链接，已删除、未提交；按 README
  `npm install` 后可运行 `player-center.mjs` / `video-zoom.mjs`。
- 分支累计范围：`web/templates/index.html`、`tests/browser/player-center.mjs`、
  `tests/browser/video-zoom.mjs`、`tests/browser/README.md`、
  `tests/browser/package.json`、`tests/http-cases/http/01-index.body`、
  `docs/rust/player-ui/`。
- 未部署、未 push、未改主工作树。
