# viewer-scroll：聊天向上翻页性能报告

- 分支：`viewer-scroll`（worktree `/home/hsy/.local/share/opencode/worktree/95311e/viewer-scroll`）
- 基线：`rust-only-v1@03edda8`（生产 rust18 前端）
- 范围：只改前端模板/测试；后端接口、schema、Alembic、播放器与下载功能不变
- 复现 harness：`tests/browser/scroll-perf.mjs`
- 原始证据：`tmp/scroll-perf/scroll-perf-{baseline-final,final,...}.json`、`tmp/scroll-perf/cpu-profile-{baseline-final,final}.json`

## 0. 结论（先看这里）

向上翻页的 600–750 ms 级停顿不是后端、也不是滚动锚点数学造成的；根因是
**每一行、每一次列表重渲染都新建一个 `Intl.DateTimeFormat`**。400 行窗口下，
一次历史页会触发约 400 次 locale formatter 构造，CPU profile 里 `intlDate`
自耗时 **5.08 s / 每轮**，把翻页的 Vue 渲染叠成 350–750 ms 的 long task。
缓存 formatter 后，同一 400 行窗口的 long task 总量从 9.1 s 降到 1.9 s。

剩余的每页成本与窗口行数成正比（Vue vnode 重建 + 原生滚动补偿）。按审计建议
把连续时间线窗口从 400 收敛到 **140**，并把预取从 200 px 提到 **750 px** 后，
40 次滚轮的最终结果：

| 指标 | 基线（400，原始代码） | 优化后（140 + 全部改动） | 目标 |
| --- | ---: | ---: | --- |
| rAF p50 | 16.7 ms | 16.7 ms | — |
| rAF p95 | 166.7 ms | **16.8 ms** | ≤33 ms |
| rAF max（3 轮中位数） | 733.2 ms | **83.3 ms** | ≤100 ms |
| long task 数量 | 32 | 8 | — |
| long task 总时长 | 9122 ms | **473 ms** | — |
| long task 最大 | 738 ms | **83 ms** | ≤150 ms |
| 锚点漂移 max | 0 px | **0 px** | ≤2 px |
| 窗口裁剪次数 / 删除行 | 2 / 91 | 7 / 343 | — |
| 最终 DOM 行 | 400 | 140 | — |
| 窗口连续性缺口 | —（未采集） | **0**（oldest id=1） | 0 |
| `/messages` p50 | 8.5 ms | **8.4 ms** | 后端不变 |
| `/messages` 单页最大 | 12 ms | **10.5 ms** | 后端不变 |

最终 3 轮逐轮：p95 `16.8 / 16.8 / 16.8`，max `100 / 66.7 / 83.3`，
long task max `93 / 82 / 83`，锚点漂移 `0 / 0 / 0`。

## 1. 测量方法（可重复）

私有 viewer（**不碰生产**）：

```bash
BACKUP_PATH=/home/hsy/project/nas/telegram-archive/tmp/ta-data/backups \
VIEWER_USERNAME=admin VIEWER_PASSWORD=testpass ALLOW_ANONYMOUS_VIEWER=false \
SESSION_DIR=/tmp/opencode/scroll-session-8972 \
target/release/telegram-archive viewer --host 127.0.0.1 --port 8972
```

fixture 为 `Profile Chat 1`（500 条消息，id 1..500，群聊；绝对路径在
`tmp/ta-data/backups`）。Chromium 桌面 1280×800，headless；每轮从重新打开该
聊天开始，预热 2 次滚轮后重置采集器，再做 **40 次** `wheel(0,-900)`、间隔
180 ms，共 3 轮：

```bash
SCROLL_LABEL=final SCROLL_ROUNDS=3 SCROLL_CPU_PROFILE=1 \
node tests/browser/scroll-perf.mjs
```

harness 采集：

- 页面内 `requestAnimationFrame` 时间戳，算 p50/p95/max 与 >33/50/100 ms 帧数；
- `PerformanceObserver('longtask')` 的条数/总时长/最大（不包含预热）；
- `/messages?` 的 Resource Timing（duration、decodedBodySize/transferSize）；
- `.message-row` 数量、`MutationObserver` 记录的新增/删除批次、窗口裁剪次数；
- **元素锚点**：滚轮前选当前可见行，记录 id 与 `getBoundingClientRect().top`；
  滚轮后按同一 id 再取 top，期望位移为浏览器实际可滚距离
  `min(900, scrollHeight-clientHeight+scrollTop)`；差值 >2 px 记为漂移。裁剪时
  应用自己的 `scrollTop` 补偿是“把内容留在原位”的预期行为，**不计入**期望位移；
- 可选 CDP CPU profile + `Performance.getMetrics` 的 LayoutDuration/
  RecalcStyleDuration/ScriptDuration（区分 JS 与布局/样式）。

对照基线时用同样的 harness，把模板还原到 `HEAD` 后重启 viewer、抓取
`SCROLL_LABEL=baseline-final`；原始数字见 `tmp/scroll-perf/scroll-perf-baseline-final.json`。

## 2. 基线（原始 400 行窗口）

原始代码（`MESSAGE_WINDOW_LIMIT=400`，`rootMargin=200px`，无 Intl 缓存）：

| 指标 | R1 | R2 | R3 | 中位数 |
| --- | ---: | ---: | ---: | ---: |
| rAF p50 | 16.7 | 16.7 | 16.7 | 16.7 ms |
| rAF p95 | 166.7 | 166.7 | 183.3 | 166.7 ms |
| rAF max | 766.7 | 733.2 | 733.2 | 733.2 ms |
| long task 数 | 32 | 32 | 32 | 32 |
| long task 总时长 | 9518 | 9066 | 9122 | 9122 ms |
| long task 最大 | 760 | 736 | 738 | 738 ms |
| `/messages` 数 | 12 | 13 | 13 | 13 |
| `/messages` p50 | 8.8 | 8.5 | 8.0 | 8.5 ms |
| `/messages` 最大 | 12 | 13 | 11.7 | 12 ms |
| `/messages` 总 payload | 472412 | 511804 | 511804 | 511804 B |
| DOM 行 | 400 | 400 | 400 | 400 |
| 裁剪 / 删除行 | 2 / 91 | 2 / 91 | 2 / 91 | 2 / 91 |
| 锚点漂移 max | 0 | 0 | 0 | 0 px |

生产参考（另一台机器、真实 116k 聊天、40 次滚轮）：368 帧、p50 16.7、
p95 87.3、max 657、26 个 long task、累计 6.26 s。本机私有 fixture 的基线更重
（32 个 long task、9.1 s），但形状一致：**帧停顿全部出现在历史页到达/裁剪时**。

CPU profile（baseline-final，3 轮中的第 1 轮）：

| 自耗时 | 占比 | 热点 |
| ---: | ---: | --- |
| 5080 ms | 34.3 % | `intlDate`（每次 `new Intl.DateTimeFormat`） |
| 944 ms | 6.4 % | `(program)`（V8/原生，含 formatter 构造的归属） |
| 359 ms | 2.4 % | 行渲染函数（Vue `renderList`） |
| 292 ms | 2.0 % | Vue runtime `get` |
| 258 + 149 + 117 ms | 3.4 % | moment 解析/时区 |
| 116 ms | 0.8 % | Tailwind Play `pf`（JIT 扫描） |
| 102 ms | 0.7 % | `escapeHtml` |

后端同一轮：`/messages` p50 8.5 ms、max 12 ms、单页 35–54 KB。**后端不是瓶颈**。

## 3. 根因与逐项改动

### 3.1 `Intl.DateTimeFormat` 二级缓存（主因，收益最大）

`intlDate` 原来对每一行、每一种格式都 `new Intl.DateTimeFormat(...)`。行模板里
`formatTime`、`formatDatePill`、日期分隔、deleted 行等都会走到它；400 行 × 每次
列表变化 = 数百次 locale 数据初始化。测量：400 行窗口 12 页历史累计 **5.08 s**
`intlDate` 自耗时，单页长任务 350–750 ms。

改动（`web/templates/index.html`，`intlDate`）：

- 按 `locale + timezone + options` 缓存构造好的 formatter（上限 64，超限清空）；
- 再按 `locale + timezone + dateStr + options` 缓存格式化结果（上限 4000，
  滚动历史时自动清空，避免无界增长）；
- `watch([currentLocale, viewerTimezone], clearIntlCaches)`，语言/时区切换立即
  失效，不显示旧格式。

400 行、旧预取下，仅此一项：

| 指标 | 基线 | +Intl 缓存 |
| --- | ---: | ---: |
| rAF p95 | 166.7 ms | 41.6 ms |
| rAF max | 733.2 ms | 183.3 ms |
| long task 数 | 32 | 23 |
| long task 总时长 | 9122 ms | 1912 ms |
| long task 最大 | 738 ms | 183.5 ms |

### 3.2 预取 200 → 750 px，单飞 + 200 ms 尾随节流

`IntersectionObserver` 的 `rootMargin` 从 `200px` 提到 `750px`（上下边界都用
同一个 `SCROLL_PREFETCH_PX`）。历史页在离顶部还有约 0.75 屏时就开始请求；后端
单页 8–10 ms，所以滚轮到达边缘时数据通常已经就绪。

为避免 sentinel 在更大的 margin 内连续触发，老页观察器加了一个 200 ms 的
**单尾随定时器**（只保留一个 timer，`loading` 门仍负责合并请求）。这不是用更大
页换取等待，页大小仍是 50。

400 行时该项把 p95 从 41.6 → 41.6（帧分布不变）、max 183 → 133 ms、
long task 总时长 1912 → 1773 ms；配合窗口收敛后才达到最终目标。

### 3.3 统一元素锚点恢复（翻页新增 + 两个裁剪方向）

新增 `withMessageWindowAnchor(mutate, {keepBottom})`：在列表变更**前**选滚动口
中心可见行（`elementFromPoint`，失败则按中心距离扫描），记录 id/top；变更后
`nextTick` 按同一行的 rect 差值修正 `scrollTop`；在底部时 `keepBottom` 让
live-tail 保持贴底。以下两处接入：

- `upsertMessages` 追加历史页：新增页在视口上方，不应移动正在读的行；
- `trimMessageWindow` 的 `'newest'` / `'oldest'`：裁剪两侧时保持可见行。

实测基线 400 与最终 140 的锚点漂移均为 **0 px**（逐轮、逐滚轮）。另外用逐帧
追踪验证了裁剪帧：可见行 top 在 `49 增 + 49 删` 前后保持常量，`scrollTop` 的
大幅变化是浏览器 flex-col-reverse 的底边补偿语义，不是用户看到的跳动。生产
反馈的“跳到 400 附近卡一下”由 700 ms 级 long task 造成，不是锚点 delta；把
停顿消掉后视觉连续。

> 说明：本地 fixture 的基线已经是 0 px 漂移，主要因为 Chromium 原生 scroll
> anchoring 与已有的 trim anchor 一起生效。本次仍把锚点路径统一到所有历史页
> 追加和两个裁剪方向，覆盖原生 anchoring 不生效的浏览器/路径，并用 harness
> 的“滚轮期望位移不计应用补偿”规则把“停顿”和“真实跳动”分开测量。

### 3.4 连续时间线窗口 400 → 140（A/B 决策，不是单独“缩小窗口”）

先只加 Intl 缓存，400 行仍 p95 41.6 / max 133 / long task 143 ms；瓶颈变成
**每页 Vue 重建 400 个行的 vnode + 原生重排**，与窗口行数近似线性。按审计建议
做窗口 A/B（每一档都靠“向前翻页再取回”保留完整历史，不是减少消息）：

| 变体 | p95 | max（3 轮中位） | long task max | long task 总时长 | 最终行 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 原始 400 | 166.7 | 733.2 | 738 | 9122 | 400 |
| +Intl，400 | 41.6 | 183.3 | 183.5 | 1912 | 400 |
| +Intl +750 预取，400 | 41.6 | 133.3 | 143 | 1773 | 400 |
| +锚点，200（无 JIT 预热） | 33.3 | 100 | 117 | 824 | 200 |
| +JIT 预热，200 | 16.8 | 100 | 107 | 719 | 200 |
| +JIT 预热，160 | 16.8 | 83.4 | 99 | 532 | 160 |
| **+JIT 预热，140（最终）** | **16.8** | **83.3** | **83** | **473** | **140** |

140 行约为 28 屏阅读量（33px 头像 + 气泡高度下），Telegram Web A 的审计值约
120 行。`oldest id=1`、continuity gaps=0：40 次滚轮确实把 500 条历史全部翻到，
窗口只是“只保留附近一段 DOM”，不是把历史截断。向下再滚 40 次可回到
`newest=500 / scrollTop=0 / gaps=0`，`loadNewerMessages` 与 trim 往返正常。

### 3.5 Tailwind Play JIT：定位 + 低风险预热

基线每轮有 **3 次** Tailwind 全量重建（首次出现的类：`scroll-to-bottom-btn`、
`loading-spinner`、`py-4`、`is-covered`、`gap-1`、`py-3`、`text-center`、
`pane-note` 等），每次 `pf` 会扫描所有 `[class]` 并替换整张样式表：
`pf` 自耗时 116→72 ms/轮，style recalc 58.8→36.0 ms/轮。它**不是** 600 ms
停顿的来源（Intl 才是），但确实是中等的样式成本。

处理：在 `#app` 外放一个 `hidden` 的临时 seed，预先带 11 个“状态切换时才首次
出现”的类；轮询到 Tailwind 生成样式表后立即 `remove()`，不污染任何选择器。
改动后同一 40 次滚轮 **0 次 JIT 重建**，`pf` 降到 72 ms、style recalc 降到
36.0 ms。没有采用全量预编译 CSS：本机无 tailwind v3 CLI/npm 网络，且全量静态
CSS 需要穷举模板所有状态类，漏项会造成某些状态无样式；风险大于收益。若后续
要做，见“未做项”。

### 3.6 最终 CPU profile

| 自耗时 | 占比 | 热点 |
| ---: | ---: | --- |
| 6037 ms | 79.1 % | idle |
| 366 ms | 4.8 % | `(program)` |
| 141 ms | 1.8 % | 行渲染（`renderList`） |
| 99 ms | 1.3 % | Vue runtime `get` |
| 72 ms | 0.9 % | Tailwind `pf` |
| 65 ms | 0.9 % | `getBoundingClientRect`（锚点/浮动日期） |
| 43 ms | 0.6 % | moment `Tt` |
| 36 ms | 0.5 % | `formatCount` |

`intlDate` 已从 5080 ms 降到约 20 ms（不在前 15）。

## 4. Telegram-tt 审计对照结论

参考了只读审计 `/home/hsy/project/nas/telegram-archive/tmp/orchestrator/telegram-tt-audit.md`
的**模式结论**，未复制其代码：

- Telegram Web A 没有虚拟列表、没有 content-visibility；其流畅来自有界切片
  （约 120 行）+ 约 750 px 预取 + 元素锚点 + Intl 两级缓存 + 行级 memo。
- 本次独立实现并实测了前四项：140 行切片（略大于其 120）、750 px 预取、
  Intl formatter/结果二级缓存、统一元素锚点恢复。
- 行级 memo 未采用（`v-memo` 不能挂 `<template v-for>`，且依赖漏项会 stale；
  当前 140 行已达标，不值得为此引入全行依赖数组的风险）；虚拟列表/
  content-visibility 也未作为主方案采用（审计建议）。
- 没有照抄 Teact/store/GramJS 或任何组件代码，仅借鉴边界与缓存模式。

## 5. 回归（最终模板）

| 门禁 | 结果 |
| --- | --- |
| `cargo fmt --check` | PASS |
| `cargo clippy --all-targets -- -D warnings` | PASS |
| `cargo test --lib` | **163 passed, 0 failed**（前端-only，数量不变） |
| `tests/browser/player-parity.mjs` | **147/147 PASS** |
| `tests/browser/player-center.mjs` | **90/90 PASS** |
| `tests/browser/video-zoom.mjs` | **76/76 PASS** |
| `tmp/player-doubletap/test-doubletap.js`（复制脚本仅改端口 8998→8978，逻辑未改） | **52/52 PASS** |
| download UX（私有 8950 + 重置 fixture） | **9/9 PASS** |
| `tests/browser/smoke.mjs` | **10/10 PASS** |
| HTTP replay | **37/37 PASS** |

HTTP replay：从最终私有 viewer 的 `/` 重新抓取
`tests/http-cases/http/01-index.body`（1,602,628 B；模板 1,602,693 B，差 65 B
仍为三个 serve-time 占位符），随后 `scripts/http-replay.sh` 37/37。replay 的
fresh files 快照按要求复制到 `tests/http-cases/http/files`（gitignored，不提交）。

download fixture 重置：清空 `media_request:*` 行；`1001:1` 保持 queued，
`1001:2` 置 error；`3003` 的两条回到 idle；刷新
`media/2002/align-pending-video.mp4.part` mtime 后**立即**跑（stale 阈值约几分钟，
拖太久会显示 Waiting for backup），9/9。

## 6. 风险、回滚、证据位置

- **窗口 140**：这是有意的时间线切片，不是隐藏历史；500 条可全部翻到，向下能
  回到 live tail。若想换回更大阅读缓冲，改 `MESSAGE_WINDOW_LIMIT` 160/200 即可，
  但 A/B 显示 200 的中位 max 为 100–116 ms、160 中位 83.4 且个别运行到
  100.1 ms，P1 余量消失。回滚时同时评估。
- **JIT 预热 seed**：写死了 11 个当前模板的 transient 类；类名改名后 seed 失效，
  只会退回“首次出现重建一次”的旧行为，不会破坏功能。seed 在生成后立即 remove，
  不参与任何业务选择器。
- **统一锚点**：只在历史页追加和 trim 路径调用；`keepBottom` 保留 live-tail 贴底；
  若需回滚，恢复 `trimMessageWindow` 内联 anchor 与 `upsertMessages` 原 push。
- **测试 fixture 只有 500 条消息**，不是生产 116k；但后端接口/索引、DOM 模式与
  窗口逻辑一致。建议在 staging/生产副本上用同一 harness 再复测一次真实长聊天。

回滚 commit 时只需 `git revert` 本分支提交；无 schema、无 Rust 行为变更。

## 7. 未做 / 后续

- 全量 Tailwind 构建时预编译 CSS：需要 tailwind v3 CLI（本机无网络/npm 缓存，
  且需穷举模板所有动态状态类）。当前用 11 类 JIT 预热已把观测到的 3 次重建降为
  0；若以后做静态 CSS，建议用 Play CDN 在 CI 中吃全模板与所有状态快照生成，
  并加“模板新增类不在产物中”的门禁。
- 行级 `v-memo`/组件边界：审计提及其价值，但 `<template v-for>` 不能直接挂
  `v-memo`，拆成单一元素/组件需要完整依赖数组；漏项会 stale（编辑、删除、
  反应、媒体完成、选择态等）。140 行已满足 P0/P1，暂不引入该风险。
- content-visibility / 虚拟列表：按审计结论未作为主方案；没有半成品代码入库。
- [x] 生产容器 A/B、真实 116k 聊天复测：viewer rust19 已完成，见 §8。

## 8. 生产验证（viewer rust19，2026-12-11）

- 镜像 `telegram-archive-rust:9.13.0-rust19`（`49ffc18e2422`，569MB）；仅 viewer 从 rust18 切 rust19，backup 保持 rust15；compose 备份 `compose.yaml.rust19-pre.bak`。
- 生产 `/` = **1,592,632 B**，health ok，viewer ERROR/panic 0。
- 同一真实聊天（BJ核心仓，116k 消息）与 rust18 基线相同的 40 次滚轮脚本，两轮：

| 指标 | rust18 基线 | rust19 R1 | rust19 R2 | rust19 中位 |
| --- | ---: | ---: | ---: | ---: |
| 帧 p95 | 87.3 ms | 28.1 ms | 27.9 ms | **28.0 ms** |
| 帧 max | 657.2 ms | 102.5 ms | 105.3 ms | **103.9 ms** |
| long task 数 | 26 | 10 | 10 | **10** |
| long task 总时长 | 6263 ms | 585 ms | 569 ms | **577 ms** |
| long task 最大 | 648 ms | 84 ms | 83 ms | **83.5 ms** |
| 最终 DOM 行 | 398 | 140 | 140 | **140** |

结论：生产 600 ms 级停顿消失；P0（无 >150ms long task）通过。帧 max 中位
103.9 ms 是单个帧略高于 100 ms 的 P1 余量边缘，long task 本身仍 ≤84 ms；
若要把 max 压到 100 ms 以下，需要继续拆行渲染或再评估窗口 120，当前不再
为几毫秒牺牲阅读缓冲。后端 `/messages` 不变。


## 9. B 方案：首屏滚动条稳定（B1/B2 A/B，2026-12-11 追加）

用户反馈 rust19 打开聊天时滚动条只有 50 行，向上滑一段后才变成最终 140 行。
本轮把 `scroll-perf.mjs` 扩展出一个 **open probe**：从点击聊天开始，
`PerformanceObserver('longtask')` + 首行后的逐帧/变更 trace，记录
click→首行、首行后 0/100/300/1000 ms 的 `rows/scrollHeight/thumb`、
首个 140 行时刻、打开 long task；滚轮阶段继续记录每步后的
`rows/scrollHeight/thumb`。三个变体各 3 轮：

| 指标 | 当前 rust19（首屏 50，窗口随滚动增长） | B1 首屏直接 140 | B2 首屏 50 + 空闲填到 140 |
| --- | ---: | ---: | ---: |
| click→第一行（中位） | 352.2 ms | 393.1 ms | **336.4 ms** |
| 首行后达到 140 行 | 不在首屏（滚轮后才到） | **0 ms（首行即 140）** | **149.4 ms**（3 轮 143–206） |
| 打开阶段 long task 最大 | 112 ms | **178 ms** | **113 ms** |
| rows @首行/100/300/1000 ms | 50/50/50/50 | 140/140/140/140 | 50/100/140/140（R3 的 +100 为 140） |
| scrollHeight @首行/100/300/1000 ms | 3874/3874/3874/3874 | 10734/10734/10734/10734 | 3874/10734/10734/10734（R2 的 +100 为 7664） |
| 首行→满窗口的长度跳变 | 滚轮中 3874→10620 | **0 px** | **6860 px，一次**（50→100→140 两个 batch） |
| thumb @首行 | 0.179 → 滚轮中 0.179→0.065 | 0.069→0.065 | 0.193→0.091→0.065 |
| 滚轮阶段 rows min/max | 50 / 140 | **140 / 140** | **140 / 140** |
| 滚轮阶段 scrollHeight | 3874 → 10620 | 10601–10905 | 10601–10905 |
| 滚轮阶段 thumb | 0.179→0.065 | 0.0637–0.0656 | 0.0637–0.0656 |
| 滚轮 p95 / max | 16.8 / 83.3 ms | 16.8 / 83.4 ms | **16.8 / 83.3 ms** |
| 滚轮 long task max | 88 ms | 85 ms | **87 ms** |
| 锚点漂移 max | 0 px | 0 px | 0 px |
| 滚轮阶段 `/messages` p50 | 8.3 ms | 8.5 ms | **8.5 ms** |

> 滚轮阶段 B1/B2 的 `scrollHeight` 有 304 px（2.8%）的起伏，是因为窗口向前
> 滑动时换成了一组高度不同的消息（行数始终是 140），不是像 50→140 那样
> 单调增长；thumb 比例始终在 0.0637–0.0656 之间。

**选择 B2，理由：**

- B1 确实做到“首行即最终滚动条”，首行只比 B2 慢 56.7 ms（<100–150 ms 的
  优先阈值），但它把 140 行的**首次 mount** 压进一个打开 long task：
  **178 ms（R1 213）**，超过验收的“无 >150 ms long task”；生产 116k 聊天
  风险更大。
- B2 首行比当前 rust19 还快 15.8 ms（336.4 vs 352.2，同机器同 fixture，
  首屏仍是 50 行，预取在首帧之后才开始）；打开 long task 中位 **113 ms**，
  3 轮最大 136 ms，低于 150。
- B2 的滚动条在一个明确短窗口内到最终值：首行后 **143–206 ms**（中位
  149 ms），只发生一次 6860 px 的高度跳变（50→100→140）。此后 40 次滚轮
  行数恒 140、thumb 0.064–0.066、滚动指标与 B1 相同。
- B2 没有用“更大初始页”或“减少消息”；仍是 50 的首屏 + 90 条空闲预取，
  完整 500 条历史可翻到（oldest id=1、continuity gaps=0）。

### 9.1 B2 实现细节

- 首屏保持 `limit=50`；`selectChat`/`selectTopic` 在 `scrollToBottom` +
  `setupMessagesScrollObserver` 之后调用 `scheduleInitialWindowPrefetch()`。
  搜索/置顶/跳转/`options.skipInitialLoad` 路径不调度（或由 reset 取消）。
- `requestIdleCallback(run, {timeout:400})`；无 rIC 时 `setTimeout(run, 150)`。
  首屏第一帧不受影响。
- 首次预取 50 条、第二次 40 条，合计 140；**只追加更旧的消息**，不动最新
  50 条，所以底部实时视图和 `newest=500` 保持。
- 每个 chunk 后 `await nextTick()`，再 `requestAnimationFrame` +
  `setTimeout(0)` 让出一个绘制帧，再取下一 chunk；两段渲染不会合并成一个
  180 ms 级 mount 任务。
- 当前 `/messages` 的 cursor 行是**包含在结果里的**（`before_id=362` 会返回
  362 本身）。预取请求因此取 `take + 1`，过滤掉当前 cursor 行再追加；
  否则边界行会重复，窗口永远差一行，并出现反复 `limit=1` 的循环（本轮早
  期 B2 实现实际踩到过，248 个重复请求）。
- 单飞/可取消：`initialPrefetchSeq` + `chatVersion`；每次 await 后检查
  `selectedChat`、`messageFilterOn()`、`showPinnedOnly`。独立
  `initialPrefetching` 门只挡 sentinel observer，不占用全局 `loading`，
  所以搜索/跳转/置顶不会被预取阻塞；`resetMessagePagination`、切换
  chat/topic、打开置顶、任何 `loadMessages` 都会 cancel（in-flight 响应
  由 seq 丢弃）。
- 失败/401：预取静默返回，首屏不受影响；用户正常向上滚时仍走原 sentinel
  路径。
- 取消句柄按来源分开：`initialPrefetchViaIdle` 记录这次 handle 来自
  `requestIdleCallback` 还是 `setTimeout`；cancel 只调用对应的
  `cancelIdleCallback` / `clearTimeout`，绝不跨 API 混用。
- `initialPrefetching` 时 sentinel observer 只跳过自己的触发；普通页面加载
  （`loadMessages`）仍会 cancel 预取并接管。打开聊天搜索时也 cancel
  （`openChatSearch`），关闭搜索后重新调度；置顶打开/关闭同样 cancel/重新
  调度。
- **立即上滑实测**（首行后 0–100 ms 内滚轮）：1 次滚轮实测预取请求在首行
  前后即发出（-8 ms/+62 ms），首行后 100 ms 窗口已到 140，加载指示器始终
  false，scrollTop 保持 -3970；5 次快速滚轮同样保持 -7570，无停顿/回弹。
  只有真正滚到 sentinel 的 `loadMessages` 才会取消在途预取（见下）。
- 打开后的 `scrollToBottom`：非 immediate 的**第一次同步 snap 永远执行**
  （搜索/跳转回 live、auto-refresh 等合法回底不被静默跳过）；只有 rAF 以及
  100/300 ms 的延迟重试和对应的 `primeMobileScroll` 在读者已离开底部超过
  200 px 时跳过，避免打开后追媒体高度的 retry 拉回上滑视图。实测：上滑到
  -3600 后调用一次非 immediate `scrollToBottom()` 立即到 0；`scrollToLatest`
  （immediate）仍强制到 0；打开后 0–100 ms 上滑时延迟重试不拉回。
- 聊天切换测试（人为把预取响应延迟 500 ms 后立即切 Profile Chat 2）：
  最终仍是新聊天 140 行、无旧聊天 `First1` 行，旧响应被丢弃。
- 搜索/置顶 in-flight 取消测试（同样延迟 500 ms）：打开聊天搜索后 800 ms
  内 rows 保持 50（没有旧聊天/旧窗口行），关闭搜索后回到 140；打开置顶后
  只有 2 条 pinned 行且保持，关闭后重新填到 140。
- 无 rIC 回退（`SCROLL_DISABLE_RIC=1`，3 轮 scroll-perf）：`setTimeout` 路径
  仍到 140 行（首行后中位 294 ms），打开 long task max 120 ms，滚轮
  p95 16.8 / max 66.6 / LTask 84 ms / 锚点 0。
- 句柄审计（浏览器内 mock）：idle 路径 `cancelIdleCallback(424242)` 调用、
  `clearTimeout(424242)` 0 次；timeout 路径创建的 handle 被 `clearTimeout`
  取消、未调用 idle 取消。
- 向下回 live tail：40 次向下滚轮后 `newest=500、scrollTop=0、rows=140、
  gaps=0`。

### 9.2 B2 回归（最终模板）

| 门禁 | 结果 |
| --- | --- |
| `cargo fmt --check` / clippy `-D warnings` | PASS |
| `cargo test --lib` | **163 passed** |
| player-parity / player-center / video-zoom | **147/147 / 90/90 / 76/76** |
| double-tap（复制脚本仅改端口，逻辑未改） | **52/52** |
| download UX（重置 fixture + 跑前 touch `.part`） | **9/9** |
| smoke | **10/10** |
| HTTP replay（重抓 `01-index.body` = 1,602,628 B） | **37/37** |

### 9.3 风险 / 回滚

- **立即向上滚不会取消预取**：`handleScroll` 没有 cancel，sentinel observer
  在 `initialPrefetching` 时只是让出触发；实测首行后 0–100 ms 内上滑 1 次和
  5 次滚轮，预取都继续到 140，滚动位置保持，无 loading/停顿。此前“会取消”
  的描述不准确，已按实测改写。
- 只有读者在预取完成前**真的滚到 sentinel** 时，`loadMessages` 才会取消
  在途预取并由普通分页接管；这条路径功能正常，但第一屏滚动条会按 50→100→140
  增长（与旧行为相同）。
- 预取失败/慢网络时，滚动条停在当前行数，向上滚由 sentinel 正常补齐；
  不会出现空白或 toast。
- 若必须“首帧即最终滚动条”，可回退到 B1：首屏 `limit=MESSAGE_WINDOW_LIMIT`，
  但要接受打开 long task 178 ms（本 fixture）和更大的生产风险。回滚 B2 只需
  移除 `scheduleInitialWindowPrefetch` 调用与相关函数；或 revert 本轮 commit。

## 10. B2 生产验证（viewer rust20，2026-12-11）

- 镜像 `telegram-archive-rust:9.13.0-rust20`（`397fa9c51eb8`）；仅 viewer 切 rust20，backup 保持 rust15；compose 备份 `compose.yaml.rust20-pre.bak`；生产 `/` = **1,602,628 B**，viewer ERROR 0。
- 真实 116k 聊天（BJ核心仓，相册密集）：
  - 首行 1,209 ms；首行后滚动条采样：+24 ms 8 行/4,012 px/thumb 0.186；+253 ms 12 行/6,370/0.117；+358 ms 21 行/10,622/0.070；此后稳定。
  - **在首行后约 358 ms 达到最终滚动条长度**，只发生一次 thumb 0.186→0.070 的收缩；没有 Tailwind style rebuild（观察期 0 次）。
  - 稳定后 40 次向上滚轮：p50 16.7 ms、p95 **17.7 ms**、max **85.6 ms**、long task 5 个/总 303 ms/最大 **80 ms**；无 >150 ms。
  - 该聊天是相册密集聊天，140 条 raw messages 只渲染 **21 个 `.message-row`**（大量相册合并）；scrollHeight/thumb 才是滚动条指标，不能用行数代替。
- 取舍：B2 有一次约 0.3 s 的可见 thumb 收缩，但不再在向上翻页过程中增长；B1 可做到首行即 140 行、零收缩，但本 fixture 打开 long task 178 ms，生产相册聊天风险更高。因此保留 B2。
- 证据：本轮生产采样为 `tmp/prod-perf/scroll-b2-prod.json`（初版采样未等到稳定点）；稳定点数据见本节。后续若要让首帧零收缩，走 B1 并重新测生产打开长任务。
