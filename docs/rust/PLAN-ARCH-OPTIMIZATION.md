# Rust Telegram Archive — 整体架构优化规划

版本：v1（2026-12-08）｜ 状态：待评审、待开工
受众：执行任务的模型（含低端模型）。本文档是任务书：**逐卡执行、逐条验证，不需要额外决策**。
任何与本文档冲突的直觉都要以本文档为准；拿不准就停下来报告，不要猜测。

---

## 0. 如何使用本文档

1. 先通读 **第 1 节（现状）** 和 **第 3 节（执行总则）**，再看任务卡。
2. 任务按 **第 2 节的总表顺序** 执行。默认一次只做一张卡；有两卡可并行的说明时再并行。
3. 每张任务卡包含：目标、证据、涉及文件、参考实现、详细步骤、专属验证、验收标准、风险与回滚、陷阱。
4. 每张卡做完必须：跑第 6.1 节的标准门禁；按第 3.5 节的格式写报告；在 **第 6.5 节状态表** 打勾。
5. 全部卡做完后，按 **第 5 节（集成与发布 rust5）** 统一发布，中间不得单独部署。

### 0.1 红线（违反即失败）

- **绝不禁用媒体下载**，也不以「磁盘容量」为由减速/停更。容量由用户负责。
- **绝不修改 Python 代码**（`telegram_archive/`、`tests/` 下的一切）。Python 是行为参考。
- **绝不 commit / push / 建分支**。本仓库当前所有 Rust 工作都在未提交状态，保持原样。
- **绝不直接在生产 NAS（192.168.31.28）上做实验**，除非任务卡明确写了「允许触达 NAS」的步骤。
- **绝不覆盖 `rust/target/release/telegram-archive`**（现役 release 二进制），直到第 5 节集成阶段。
- 门禁不绿不上报「完成」。与预期输出不符时**停下并报告**，不要自行绕路。

### 0.2 代码通读状态（2026-12-08）

- 已完成全部 Rust 源码通读（37 个 `rust/src/**/*.rs` + `db/sql/schema.{sqlite,postgres}.sql`），本文件的行号已按通读结果校正。
- 第一波并行 T1/T2/T3 已派发：三者文件域零交集，各自使用 `tmp/target-t1|t2|t3`、私有 fixture 与指定端口；全局回放/parity/pytest/浏览器门禁由编排者在三卡返回后串行执行。
- 基线 release 二进制哈希：`ef0b372a09edff52c6301f6f27b1444d7edb5d2d7f6ecda60f62683413f337ad`（`tmp/orchestrator/baseline-binary.sha256`）；派发时已记录 `git status` 快照，全部 Rust 工作仍为未提交状态。

---

## 1. 现状盘点

### 1.1 系统全景

```
浏览器 ──► Rust viewer (axum, :8010 容器) ──► SQLite/PG (schema 044)
              │                              ▲      │
              └─ 静态资源 /app/telegram_archive/web  │ media 文件目录
              （i18n 词典 + index.html）             │ （.part 续传、只增）
                                                     ▼
Telegram API ◄── Rust backup (schedule 容器) ── store ──► 消息/媒体行
              grammers client (SOCKS5 proxy 已启用)
              单流下载 · 洪水退避 · EVENT_WEBHOOK · VERIFY_MEDIA

Python 原版（telegram_archive/）＝ 行为参考，不再运行；NAS 上仅 Rust 双容器。
```

数据面：消息在 SQLite（生产库小，几百 MB 级）；媒体以文件形式落在 `/data2/telegram-archive-data/backups/media/`（当前 2.4 TB / 15 TB）。数据库快照：`/data2/telegram-archive-data/backups/telegram_backup.pre-rust.db`（切 Rust 前的 Python 状态）。

### 1.2 文件地图（执行任务时用）

| 路径 | 职责 |
|---|---|
| `rust/src/config.rs` | 环境变量解析、默认值、`log_unsupported_warnings()`（:1018，差距告警清单）、proxy 解析（:1267 MTProxy 拒绝） |
| `rust/src/telegram/media.rs` | 下载主路径：`PartPlan`（:838）、`part_path`（:852）、`transfer_to_part`（:1021）、`download_for_message`（:1245）、`retry_pending_media_downloads`（:1907）、`verify_media_files`（:2410） |
| `rust/src/telegram/backup.rs` | 扫描、检查点、folder 解析（:234 `resolve_folder_include_chat_ids`）、gap-fill、维护 |
| `rust/src/telegram/listener.rs` | 实时监听（编辑/删除/reaction/pin 等） |
| `rust/src/telegram/connection.rs` | 洪水策略、重连、重试预算 |
| `rust/src/scheduler.rs` | `schedule` 循环：`run_backup_job`（:237）、`run_post_backup_gap_fill`（:254）、`heartbeat_loop`、转录 drain |
| `rust/src/web/public.rs` | 检索 API：`search_count`（:2692，count 带 `LIMIT 10000` 封顶）、`search_messages`（:2788，**当前性能瓶颈**）、chats/messages/stats |
| `rust/src/web/auth.rs` | 登录/logout（含 push 清理） |
| `rust/src/db/queries.rs` | 目前只有 `fetch_json`/`fetch_json_binds` 两个包装（16 行）；检索 SQL 内联在 public.rs，T15 需把它建成真正的查询模块 |
| `rust/src/db/schema.rs` | 建表/PRAGMA/版本守卫（044，<044 拒绝） |
| `rust/src/util.rs` | `init_tracing`（RUST_LOG 优先，LOG_LEVEL 映射）、公共 helper |
| `rust/Cargo.toml` | `grammers-client 0.12` **已启用 `proxy` feature**（:35） |
| `rust/message-utils-rs/` | rust-anything 附属 crate（gate 用） |
| `rust/tests/` | 集成测试 `db_smoke.rs`、`realtime_producer.rs` |
| `rust/scripts/` | bench-viewer.sh、cli-parity.sh、db-http-parity.sh、pg-parity.sh、export-parity.py、parity.py、realtime-pg-test.sh、healthcheck.sh、replay-viewer.sh、run-parity.sh 等 |
| `rust/app-cases/` | 28 个 CLI 回放案例 |
| `tests_rust/rust_shim.py` | pytest → Rust viewer 转发（`TA_RUST_HTTP`、`TA_RUST_TRANSLATE_OVERRIDES`、`TA_RUST_VIEWER_BIN`） |
| `tests_browser/smoke.mjs` | Playwright 冒烟（Chromium 锁定） |
| `Dockerfile.rust` | 仓库内镜像（`debian:bookworm-slim` 底座，COPY 整个 web assets） |
| `.github/workflows/rust.yml` | CI：fmt/clippy/test/release + replay（条件）+ PG parity（条件） |

Python 参考（只读）：

| 路径 | 对应任务 |
|---|---|
| `telegram_archive/web/main.py:2437 search_messages` | T1 |
| `telegram_archive/db/adapter.py:8035 search_messages_global` | T1 |
| `telegram_archive/parallel_download.py`（issue #183 分块并发下载） | T2 |
| `telegram_archive/telegram_backup.py:5458 _should_parallelize`、`:5617` chat description | T2/T5 |
| `telegram_archive/config.py:1086-1106` reaction resweep 环境 | T4 |
| `telegram_archive/telegram_backup.py:1302/1777/3313/3838 resweep 循环` | T4 |
| `telegram_archive/folder_utils.py`、`listener.py` | T6 |
| `telegram_archive/connection.py`（MTProxy 语义） | T7 |
| `telegram_archive/scheduler.py` | T8 |

### 1.3 部署拓扑（NAS 192.168.31.28）

- SSH：`ssh -p 2222 -i ~/.ssh/id_ed25519_nas -o IdentitiesOnly=yes -o BatchMode=yes root@192.168.31.28`
- Compose：`/data/dockge/stacks/telegram-archive/compose.yaml`；当前镜像 `telegram-archive-rust:9.13.0-rust4`（viewer + backup 两容器）
- 数据：`/data2/telegram-archive-data/`；媒体 `_shared/`；游标在 `sync_status`
- 两套镜像谱系并存（T10 要统一）：
  - 仓库 `Dockerfile.rust`：`debian:bookworm-slim`（未被生产使用）
  - 生产镜像：在开发机 `tmp/rust-runtime/Dockerfile` 从 `telegram-archive-viewer:9.13.0-i18n-lean-3202f2c`（Python viewer 底座）派生，COPY Rust 二进制 + web assets

### 1.4 质量基线（门禁数字，T 系列任务完成前不应下降）

| 门禁 | 基线 | 说明 |
|---|---|---|
| `cargo test --lib` | **89 passed** | |
| `cargo clippy --all-targets -- -D warnings` | 通过 | |
| `cargo fmt --check` | 通过 | |
| CLI 回放 `rust-anything app replay .` | **28/28** | 依赖 gitignored fixtures：`tmp/align-data`、`tmp/import-py`；干净 checkout 只有 2 个 help 案例 |
| HTTP 回放 `rust-anything app replay tmp/http-replay` | **37/37** | 依赖 `tmp/http-replay`；`01-index.body` 必须等于当前合并 i18n 的 index.html（1433809 字节） |
| `rust-anything gate rust/message-utils-rs` | **209/209** | |
| `cli-parity.sh` | 27/27 | |
| `db-http-parity.sh` | SQLITE PARITY: OK | |
| `pg-parity.sh` | 通过 | |
| `export-parity.py` | 6/6 | |
| `realtime-pg-test.sh` | REALTIME: OK | |
| pytest shim | **314 passed**（原版测试子集，累计 12 文件） | 已知 3 个真 gap 已修；剩余 skip 见 `tmp/agent-s3/REPORT.md` |
| 浏览器冒烟 `node tests_browser/smoke.mjs` | 10/10 | |
| bench（21 万消息 fixture） | 见 1.5 | |

### 1.5 已确认的性能与行为差距（本规划要解决的对象）

| 差距 | 证据 | 归属 |
|---|---|---|
| 全局搜索慢：Rust p50 483ms / p95 1364ms vs Python 181/189ms（**2.67x**，唯一变慢的端点） | S4 基准；EXPLAIN：Rust 先 join 全部 2.1 万命中再临时 B-tree 排序，最后才 LIMIT 50；count 另耗 ~130ms | **T1** |
| 媒体下载单流：~0.44 MB/s，补录几个月起步 | 生产实测；Python 有 #183 分块并发 | **T2** |
| sqlx slow-stat 警告 1–1.8s（备份路径写库） | 生产日志 WARNING | **T3** |
| `PARALLEL_DOWNLOAD_ENABLED` 等 10 项环境变量「不支持」警告 | `config.rs:1018 log_unsupported_warnings()` | **T2/T4/T5/T7** |
| 行为差距：reaction re-sweep、chat description 抓取、listener 每轮 folder 快照、pending-drain 与 gap-fill 时序 | 与 Python 对照 | **T4/T5/T6/T8** |
| MTProxy 在配置解析期被硬拒绝 | `config.rs:1267` | **T7** |
| 两套镜像谱系并存；交付靠手工 `docker save|ssh`；CI replay 依赖本机 fixtures | 见 1.3 | **T10/T11/T12** |
| 镜像无分服务 healthcheck；日志未轮转 | `OPERATIONS.md` | **T13/T14** |
| 检索 SQL 内联在 `public.rs`；`tmp/target-*` 十几个旧构建目录 | 代码浏览 | **T15** |

---

## 2. 优化任务总表（执行顺序）

| ID | 任务 | 优先级 | 依赖 | 冲突文件（排他） | 预估 | 量化验收 |
|---|---|---|---|---|---|---|
| **T1** | 搜索两阶段重写（S7） | **P0** | 无 | `web/public.rs` | 1 天 | search p50 < 200ms；全门禁 |
| **T2** | 并行媒体下载 | **P0** | 无（研究可与 T1 并行） | `telegram/media.rs`、`config.rs` | 2–3 天 | 2–4 连接吞吐明显提升，ERROR=0 |
| **T3** | DB 慢查询治理 | **P0** | 无 | `db/*`、`scheduler.rs`（低） | 1 天 | 生产 1s+ 警告消失 |
| **T4** | reaction re-sweep 对齐 | P1 | 无 | `config.rs`、`backup.rs` | 1 天 | 三处 warning 消失 + 测试 |
| **T5** | chat description 对齐 | P1 | 无 | `config.rs`、`backup.rs` | 0.5 天 | warning 消失；`test_chat_description_fetch.py` 过 |
| **T6** | listener folder 快照核对/补齐 | P1 | 无 | `listener.rs` | 0.5 天 | diff 报告 + 补齐 |
| **T7** | MTProxy：研究 + 支持或文档化拒绝 | P2 | 用户确认 | `config.rs`（仅文档化时） | 0.5 天 | 结论 + 文档/实现 |
| **T8** | pending-drain 与 gap-fill 时序对齐 | P1 | 无 | `scheduler.rs` | 0.5 天 | 单测 + 时序一致 |
| **T9** | i18n 资产测试补全 | P2 | 无 | 无（新增测试） | 0.5 天 | 资产完整性检查 + 冒烟断言 |
| **T10** | 镜像谱系统一 | P2 | T9 后 | `Dockerfile.rust` | 1 天 | 单谱系跑通 viewer+backup |
| **T11** | 交付管线脚本 `deploy-nas.sh` | P2 | 无 | 新增脚本 | 0.5 天 | dry-run + 真跑一次 |
| **T12** | CI 增强（全测试 + bench 预算） | P2 | T1 后 | `.github/workflows/rust.yml`、`bench-viewer.sh` | 1 天 | CI 绿色 |
| **T13** | 分服务 healthcheck | P2 | T10 后 | NAS compose | 0.5 天 | 两服务探针生效 |
| **T14** | 日志轮转与治理 | P2 | 无 | NAS compose | 0.5 天 | 轮转配置生效 |
| **T15** | 代码健康收尾（检索 SQL 下沉、文档刷新） | P3 | 全部后 | `db/queries.rs`、`*.md` | 1 天 | 全门禁 + 文档准确 |

**执行顺序（默认串行）**：T1 → T2 → T3 → T4 → T5 → T6 → T8 → T7 → T9 → T10 → T11 → T12 → T13 → T14 → T15
**允许的并行**（仅当执行方有把握，且不同卡的文件零交集）：T1 与 T3；T4 与 T6。其余一律串行。
**发布时机**：T1–T9 完成后先发 **rust5**（性能+对齐）；T10–T14 完成后发 **rust6**（发布架构）；T15 随 rust6。

### 2.1 并行执行修订（2026-12-08，第一波 T1+T2+T3 已按此执行）

- T1/T2/T3 文件域零交集（`web/public.rs` ｜ `telegram/media.rs`+`config.rs` ｜ `db/*`+`scheduler.rs`），三卡并行。
- **门禁拆分**：并行期每张卡只跑「`cargo fmt --check` + `clippy --all-targets -D warnings` + `cargo test --lib`（≥89，只增不减）+ 卡内专属验证（用私有 fixture/端口）」。**全局门禁**（CLI 回放 28/28、HTTP 回放 37/37、cli/db-http/pg/export parity、realtime、浏览器冒烟、pytest shim、release 重建）由编排者（orchestrator）在三卡全部返回后**串行统一跑**——因为回放与 parity 脚本读写共享 fixture（`tmp/align-data`、`tmp/http-replay`）和唯一 release 二进制，并发必互相污染。
- 并行期端口分配：T1 用 8991/8992（bench-viewer 默认）；T3 如起本地 viewer 用 8993/8994；T2 不需要常驻端口。
- 并行期禁止：重建 `rust/target/release`、跑 `app replay`/`pg-parity`/`cli-parity` 等全局脚本（T3 例外：`pg-parity.sh` 是其专属验收门禁，可跑）、写 `tmp/align-data` 与 `tmp/http-replay` 原位置。

---

## 3. 执行总则

### 3.1 环境

- 工作目录：`/home/hsy/project/nas/telegram-archive`
- 工具链：Rust **1.97.1**（与 CI/Dockerfile 一致）；`rust-anything` CLI（回放/gate 用）
- Python 参考 venv：`tmp/ta-venv`（装好了 `telegram_archive`、`uvicorn`、`fastapi`、PIL 等）
- 28 核机器，允许 `CARGO_BUILD_JOBS=20`

### 3.2 私有构建目录与 fixture（历史教训，必须遵守）

- 每张卡用**自己的** `CARGO_TARGET_DIR`，命名 `tmp/target-<卡号小写>`，例：`CARGO_TARGET_DIR=tmp/target-t1`。永远不要裸用 `rust/target/`，也不要复用别人正在用的 target 目录。
- 需要读/写 fixture 时，先**私有复制**：`cp -a tmp/align-data tmp/t1/align-data`，因为运行 viewer 会写入 `viewer_sessions`/`viewer_audit_log`，污染共享 fixture 会导致 `status` 系列案例的 `size_bytes` 断言漂移（S6/S8 踩过）。
- `tmp/http-replay/rust/app-cases/http/01-index.body` 是当前合并 i18n 的 index.html（1433809 字节）。任何改 `telegram_archive/web/templates/index.html` 的任务必须同时用 `curl` 抓取新首页并 `cp -f` 更新该文件，否则 HTTP 回放必然失败。
- release 二进制只在第 5 节集成时重建；任务内用 debug 二进制验证。

### 3.3 标准门禁命令块（每张卡收尾时原样执行）

```bash
cd /home/hsy/project/nas/telegram-archive

# 1. 静态检查 + 单测（用你自己的 target 目录）
cd rust && CARGO_TARGET_DIR=../tmp/target-tN cargo fmt --check \
  && CARGO_TARGET_DIR=../tmp/target-tN cargo clippy --all-targets -- -D warnings \
  && CARGO_TARGET_DIR=../tmp/target-tN cargo test --lib && cd ..
# 期望：fmt OK；clippy 无警告；test >= 89 passed（新增测试只增不减）

# 2. 门禁与回放
rust-anything gate rust/message-utils-rs
rust-anything app replay . --build "$PWD/rust/target/release/telegram-archive"
#   期望 28/28。注意：replay 读写共享 tmp/align-data，必须安排为独占或先做私有副本核对；
#   若因他人 viewer 污染 fixture 出现 size_bytes 漂移，用私有副本 `tmp/<card>/align-data`
#   重跑并说明（记录基线仍是 28/28）。
rust-anything app replay tmp/http-replay --build "$PWD/rust/scripts/replay-viewer.sh"
#   期望 37/37
bash rust/scripts/cli-parity.sh        # 期望 27/27
bash rust/scripts/db-http-parity.sh    # 期望 SQLITE PARITY: OK
python3 rust/scripts/export-parity.py  # 期望 6/6
```

PostgreSQL 与浏览器（改动涉及 SQL 或前端时必须跑）：

```bash
bash rust/scripts/pg-parity.sh         # 期望通过（需要 docker）
bash rust/scripts/realtime-pg-test.sh  # 期望 REALTIME: OK（需要 docker）
node tests_browser/smoke.mjs           # 期望 10/10（需要 node_modules）
```

pytest shim（改动涉及 web API 时，命中相关原版测试文件）：

```bash
cd /home/hsy/project/nas/telegram-archive
PYTHONPATH=$PWD/tests_rust:$PWD TA_RUST_HTTP=1 TA_RUST_TRANSLATE_OVERRIDES=1 \
  ./tmp/ta-venv/bin/python -m pytest -p rust_shim \
  tests/<相关测试文件>.py -q
# 基线 314 passed；仅允许与本次改动无关的既有 skip/fail，需在报告里列出并说明。
```

### 3.4 改前端资源的特殊规则

- `telegram_archive/web/` 是 viewer 资源。改完必须：Python viewer 与 Rust viewer **双端起服务验证**（Python 用 `tmp/ta-venv` + uvicorn；Rust 用 debug 二进制 + `TA_ASSETS_DIR=telegram_archive/web`）。
- 任何模板改动 = 重新抓首页 → 更新 HTTP 回放 `01-index.body`。

### 3.5 任务报告格式（每张卡结束输出）

```
卡号/主题：
改动文件清单（精确到文件，不列 diff）：
门禁结果（逐项，含数字）：
专属验证结果（本卡验收标准的每一条）：
与预期不符之处（无则写无）：
遗留事项：
```

### 3.6 陷阱清单（执行前读一遍）

1. 不要「顺手」格式化/重排别的文件；`cargo fmt` 只应在自己改的文件上生效（或先确认无跨卡冲突）。
2. SQL 改动必须同时通过 SQLite（`db-http-parity.sh`）和 PostgreSQL（`pg-parity.sh`），两后端查询语义要一致（这是 schema 044 双后端架构的硬约束）。
3. 检索改动必须核对 Python 语义：排序键（`date DESC, account_id DESC, chat_id DESC, id DESC`）、`matched_in`（transcript 命中）、scope/fold 过滤、`offset` 上限（Python `le=5000`）、错误码（503/500 的区分）。
4. 下载路径改动必须保持：`.part` 续传、`FILE_REFERENCE_EXPIRED` 刷新（含 channel `PeerRef`）、洪水单一预算、`MEDIA_FLOOD_SLEEP_THRESHOLD` 吸收、pending 队列耗尽（drain）。
5. `grammers-client` 已启用 `proxy` feature（Cargo.toml:35）；`rust/MAP.md` 里「proxy 未启用」那句已过时，改文档时顺手修正。
6. `bd`（beads）在 AGENTS.md 有描述，但本机未安装 `bd` 命令；任务跟踪以本文档 6.5 节状态表为准，不要尝试装 bd 或写 MEMORY 文件。
7. 生产 NAS 上 `/tmp/viewer.env`、`/tmp/backup.env` 是 parity 用的环境快照，不是容器配置源；别动。

---

## 4. 任务卡

### T1 搜索两阶段重写（P0，S7）

**目标**：`/api/search/messages` p50 从 483ms 降到 <200ms（Python 是 181ms），结果字节级不变。

**证据**：S4 基准（21 万消息 fixture，`tmp/agent-s4/`，复测命令 `bash rust/scripts/bench-viewer.sh`）。
Rust 现实现：`web/public.rs:2692 search_count`（count 带 `LIMIT 10000` 封顶）+ `:2788 search_messages`（一次 join 全部命中后排序分页）。

**参考实现**：`telegram_archive/web/main.py:2437 search_messages`（route 语义）+ `telegram_archive/db/adapter.py:8035 search_messages_global`（两阶段查询：先取命中 key 页，再 join 该页）。

**详细步骤**：

1. 通读 Python `search_messages_global`（adapter.py:8035 起，注意 `with_transcripts`、`fold_shared`、命中 cap、排序键、`matched_in` 的来源），写出**语义对照笔记**（保存为 `tmp/t1/semantics.md`）。
2. 找出 Rust 侧 helpers：`message_search_clause`、`scope.sql_predicates`、`fold_predicate`、`chat_count_filters`（`grep -rn "fn message_search_clause\|fn fold_predicate\|fn chat_count_filters" rust/src/`）。
3. 复现并记录现状查询计划：对 21 万 fixture 执行 `EXPLAIN QUERY PLAN` 快照，保存 `tmp/t1/plan-before.txt`。
4. 重构为两阶段：
   - 阶段 A（命中页）：从 FTS 命中集（含 transcript 命中，按 `no_download` 门控）取出 `(id, date, account_id, chat_id)`，应用 scope/fold/搜索谓词，按 `date DESC, account_id DESC, chat_id DESC, id DESC` 排序后 `LIMIT ? OFFSET ?`。**只有这一页的几十行**才进入阶段 B。
   - 阶段 B：用阶段 A 的 id 集合 join `chats` + `forum_topics`，补 title/ref/topic_title 等展示字段，保持原有 JSON 字段与顺序。
   - `search_count`：复用阶段 A 的谓词 + 与 Python 一致的命中 cap（核对 adapter.py 的实际 cap 值；Rust 现值 `LIMIT 10000`）。
5. 核对并修正 `offset` 上限为 Python 的 `le=5000`（若 Rust 现在未 clamp）。
6. 记录 `EXPLAIN QUERY PLAN` 新快照 `tmp/t1/plan-after.txt`，确认不再出现「join 全量命中 + 临时 B-tree 排序后才 LIMIT」。

**专属验证**：

- `bash rust/scripts/bench-viewer.sh`：search p50 < 200ms（复测 3 次取中位数，结果存 `tmp/t1/bench.md`）。
- `cli-parity.sh` 中 search 相关案例 0 mismatch（基线就是 0）。
- pytest shim：`tests/test_tag_search.py`、`tests/test_transcript_search.py`、`tests/test_web_messages_api.py` 不出现新失败。
- HTTP 回放 37/37 + db-http-parity + pg-parity 全绿。
- 抓取前后 JSON 对比：同一查询在旧 release 二进制与新 debug 二进制上的响应体除无关字段外**完全一致**（写对比脚本存 `tmp/t1/diff.sh`，输出 diff 为空）。

**验收**：p50 <200ms；JSON 一致性脚本 diff 为空；全门禁。

**风险/回滚**：纯查询重构，不改 schema；改坏了就是回放/parity 不过，直接回退文件即可。最大风险是排序键/`matched_in` 微妙差异 → 用 JSON 一致性脚本兜底。

**陷阱**：不要顺手改 `search_tag`（`#`/`$` 标签路径）与 `/api/chats/{ref}/messages` 的搜索；两者语义独立。`search_count` 的 cap 值必须与 Python 一致，不要自己定新值。

---

### T2 并行媒体下载（P0，分两阶段：研究 → 实现）

**目标**：媒体下载吞吐从单流 ~0.44 MB/s 显著提升（目标 ≥2x），生产 ERROR=0、洪水预算内。

**证据**：单流实测 ~0.44 MB/s；Python #183 `telegram_archive/parallel_download.py`（分块并发、`os.pwrite` 按偏移写入、单一 flood 预算、事务性失败）；`telegram_archive/telegram_backup.py:5458 _should_parallelize`（开关+阈值+能力探针门控）。Rust 侧：`media.rs:1021 transfer_to_part`（单流 + `.part` 续传）；`config.rs:625-628` 已解析 `PARALLEL_DOWNLOAD_ENABLED/MIN_SIZE_MB/CONNECTIONS`，`:1190` 已解析 `PARALLEL_DOWNLOAD_PART_SIZE_KB`；`connection.rs` 是洪水预算所在地。

**阶段 1：研究（输出报告，不写生产代码）**

1. 查 grammers 0.12 是否支持「同账号同 DC 多 MTProto sender」：看 `grammers-client` 源码/文档（`Client` 是否可 clone 复用 session、`Session` 是否 Send、`mtproto::transport` 连接模型）；在 `tmp/t2/` 下写最小实验（POC，可连不上网）验证 API 可行性。
2. 给出三选一结论（**任何非 A 的选择必须先报告用户批准**）：
   - **A（对标 Python）**：单文件分块、多连接并发、按偏移写入、失败整体重传。
   - **B（保守）**：跨文件并发 N=`PARALLEL_DOWNLOAD_CONNECTIONS` 个 worker，每文件仍走现有单流 + `.part` 续传。吞吐同样可翻倍，且不动传输核心。
   - **C**：grammers 无法支持 → 保留警告，写清原因进 `OPERATIONS.md`。
3. 报告存 `tmp/t2/research.md`。

**阶段 2：实现（按批准路线）**

路线 A：
1. 新建 `rust/src/telegram/parallel.rs`，移植 `parallel_download.py` 的约束：连接数封顶（默认 4，< Telegram ~20 连接悬崖）；分块大小 `PARALLEL_DOWNLOAD_PART_SIZE_KB`（默认 512）；块失败即取消兄弟任务、删除 `.part` 重来（与 Python 事务语义一致）；`FLOOD_WAIT` 原样上抛给 `connection.rs` 的单一预算（**不得自建第二个退避**）。
2. 在 `download_for_message`/`download_for_message_with_peer` 加门控，等价 `_should_parallelize`：`parallel_download_enabled is true` + `file_size >= min_size` + 能力探针（失败一次即整轮禁用并 warn，同 Python `_parallel_download_disabled`）。
3. `retry_pending_media_downloads` 与 pending-drain 路径复用同一门控；`VERIFY_MEDIA` 重下也走正常路径。
4. 删除 `config.rs` 里 `PARALLEL_DOWNLOAD_ENABLED` 的警告，改为 INFO 启用日志。
5. 单元测试：分块拼接正确性、阈值门控、失败回退单流、洪水预算唯一性。

路线 B：
1. 在 `retry_pending_media_downloads` 与 sweep 下载循环外包一层 `tokio::sync::Semaphore(N)` worker 池；每文件内部逻辑零改动。
2. 注意 `download_attempts` 计数与 pending 队列顺序（`ORDER BY` 不变），worker 只并行不重排语义。
3. 同 4/5，另加「池上限生效、池外单流」测试。

**专属验证**：

- 单测 + 标准门禁（CLI 28/28、HTTP 37/37 等，见 3.3）。
- **NAS 实网测试（本卡明确允许触达 NAS）**：按第 5 节做一次小批量发布（或经用户同意后用 `telegram-archive backfill` 子命令指定窗口测试），观察：吞吐提升倍数、`download_attempts` 分布、`.part` 文件、ERROR=0、flood 日志是否在 `MAX_FLOOD_*` 预算内。记录到 `tmp/t2/nas-test.md`。

**验收**：吞吐 ≥2x 或给出明确的瓶颈结论；ERROR=0；洪水预算内；`PARALLEL_DOWNLOAD_ENABLED=1` 打开后无异常退出。

**风险/回滚**：flood 风险最高 → 默认值保持 OFF；任何异常把 env 关掉即回到 rust4 行为。生产媒体只增不删，失败只是没下完。

**陷阱**：别动 `MEDIA_FLOOD_SLEEP_THRESHOLD` 吸收逻辑与 `DOWNLOAD_TIMEOUT_SECONDS` 的 chunk 超时语义；别引入第二个退避循环；别用全局静态客户端共享。

---

### T3 DB 慢查询治理（P0）

**目标**：生产 backup 容器里 1–1.8s 的 sqlx slow-stat WARNING 消失或降到可解释的少数。

**证据**：生产日志只有 `PARALLEL_DOWNLOAD_ENABLED` 与 sqlx slow 1–1.8s 两类 WARNING（rust3/rust4 观察）。

**详细步骤**：

1. 拉一份生产 DB 的**只读副本**到 `tmp/t3/`（`docker exec telegram-viewer sqlite3 .backup` 或 scp；DB 本身小，媒体文件不要动）。对副本跑 `EXPLAIN QUERY PLAN` 找出慢语句（重点：`media` 更新、`sync_status` 更新、消息批量插入、`messages_fts` 维护）。
2. 审计 `rust/src/db/schema.rs` 的 PRAGMA：确认 WAL、`busy_timeout`（≥5s）、`synchronous` 设置与 Python 一致；`journal_size_limit` 等。
3. 审计写路径批量化：`backup.rs`/`store.rs`/`media.rs` 是否存在逐条事务（Python 用单事务批量）；`scheduler.rs` 的 `run_maintenance`（:379）与统计刷新（:399）是否在高峰期跑。
4. 定位最慢语句 → 逐条改（加索引 or 批量 or 事务合并），每改一条重跑副本 EXPLAIN 对比。
5. 若发现索引缺口，索引定义必须同时落在 schema 与 Python 的 alembic 对应结构之外（不能破坏 `pg-parity.sh` 的 schema diff）——**先确认再动手**，拿不准就只做批量/事务层优化。

**专属验证**：对 `tmp/t3/` 副本跑一次 `schedule`（dry 模式或断网）观察 slow-stat；pg-parity schema 0 diff 保持。

**验收**：slow-stat 警告在生产日志消失（部署 rust5 后复查）；全门禁。

**风险/回滚**：索引改动影响 schema 对齐 → 不放心就跳过索引、只做批量；任何 DB 改动前备份副本。

**陷阱**：schema diff 是 0 的基线不能破；不要在 viewer 活跃时对生产库做任何 DDL 实验。

---

### T4 reaction re-sweep 对齐（P1）

**目标**：`REACTION_RESWEEP_DAYS/MAX_PER_CHAT/BATCH_DELAY_SECONDS` 三参数生效，config.rs 三处警告移除。

**参考**：`telegram_archive/config.py:1086-1106`（参数语义）；`telegram_archive/telegram_backup.py:1302/1777/3313/3838`（`_load_resweep_cycle`/`_finalize_resweep_cycle`/`_resweep_reactions`/`_ensure_resweep_state`）。

**详细步骤**：

1. 读 Python 实现，写语义笔记 `tmp/t4/semantics.md`（窗口计算、每 chat 上限、批次延迟、flood 交互、状态落库位置）。
2. 在 Rust `backup.rs` 对应 sweep 位置实现；状态字段若 Python 存在库内，核对 schema 字段是否已有（`schema.rs`），没有则**不新增列**（先报告——schema 必须与 Python 044 一致）。
3. 移除 `config.rs:1037-1053` 三处警告，替换为启用日志。
4. 测试：边界（days=0 禁用、max_per_chat 截断、delay 下限）。

**验证**：门禁 + pytest `tests/test_telegram_backup.py` 相关 case（shim 或直接对照 Python 行为）。

**验收**：warning 消失；逻辑与 Python 逐条对照通过（写成对照表）。

---

### T5 chat description 对齐（P1）

**目标**：`DOWNLOAD_CHAT_DESCRIPTION=1` 时抓取频道/超级群的简介与成员数，警告移除。

**参考**：`telegram_archive/telegram_backup.py:5617-5650`；pytest `tests/test_chat_description_fetch.py`。

**详细步骤**：

1. 读 Python 实现（何时触发、存储列、异常吞掉方式——`Could not fetch a chat description` 只 warn）。
2. 核对 `schema.rs` 中 chats 表是否已有 description/成员数字段（044 应已有，Python 在写）。
3. Rust `backup.rs` 对应位置实现（grammers 获取 `FullChat`/participants_count 的 API 对应物）；失败仅 warn，不影响主流程。
4. 移除 `config.rs:1055-1058` 警告。

**验证**：`test_chat_description_fetch.py` 经 shim 通过；门禁。

---

### T6 listener 每轮 folder 快照核对（P1）

**目标**：确认并关闭与 Python listener 的 folder 快照差异。

**现状**：Rust `backup.rs:234-304` 已实现 `resolve_folder_include_chat_ids`（`FolderPeers`、whitelist 语义、删除 folder 拒绝等）；Python 参考 `folder_utils.py`、`listener.py`。

**详细步骤**：

1. 逐条对照 Python listener 的「每轮运行前解析 folder → 快照 → 本轮生效」时序与 Rust `listener.rs`/`backup.rs` 的调用点，输出 diff 清单 `tmp/t6/diff.md`。
2. 差异属于实现缺失 → 补；属于无差异 → 文档化「已对齐」并在报告中给出对照证据。
3. 不猜测：找不到差异就写「未发现差异 + 依据」。

**验证**：pytest `tests/test_account_fold_followups.py`、`tests/test_account_filters*.py` 相关 case；门禁。

---

### T7 MTProxy：研究 + 支持或文档化拒绝（P2，先向用户报结论再动手）

**现状**：`config.rs:1267` 在解析期拒绝 `TELEGRAM_PROXY_TYPE=mtproxy`（比「失败在登录前」更早、更清晰）。生产实际用 SOCKS5，此卡影响面小。

**详细步骤**：

1. 查 grammers 0.12 / grammers-crypto 是否支持 MTProxy（obfuscated2）；结论写入 `tmp/t7/research.md`。
2. 可行 → 实现 proxy 握手 + 走通 `test_telegram_proxy.py`；不可行 → **保持硬拒绝**，并把理由写进 `OPERATIONS.md`；顺手修正 `rust/MAP.md` 里「proxy feature 未启用」的过时句子（实际已启用，Cargo.toml:35）。

**验收**：结论明确 + 文档/实现落地；不引入静默绕过。

---

### T8 pending-drain 与 gap-fill 时序对齐（P1）

**目标**：`scheduler.rs` 备份后的 pending-media drain 与 gap-fill 的执行顺序/交错方式与 Python 一致。

**参考**：`telegram_archive/scheduler.py`；Rust `scheduler.rs:237 run_backup_job`、`:254 run_post_backup_gap_fill`。

**详细步骤**：

1. 对照 Python scheduler 的「备份 → drain → gap-fill」时序与条件（失败是否跳过后续、是否有独立锁）。
2. 差异 → 修；写单测（mock store，验证调用顺序）。
3. 无差异 → 写时序对照笔记存证。

**验证**：门禁；单测覆盖顺序断言。

---

### T9 i18n 资产测试补全（P2）

**目标**：让 i18n 资产成为被测试保护的对象，避免回归。

**详细步骤**：

1. 新增 Rust 测试（`web` 模块下）：`TA_ASSETS_DIR` 缺失/存在时的行为；`/static/i18n/languages.json` 可解析且与 `en/es/zh-hans/zh-hant.json` 键集一致（每个词典键数 = languages.json 声明）。
2. `tests_browser/smoke.mjs` 增加断言：语言切换器存在、切到 `zh-hans` 后某已知文案变化。
3. pytest 侧若有现成 i18n 前端测试（`grep -rl i18n tests/`，此前无命中）则不移植，记录结论。

**验证**：新测试通过；浏览器冒烟 10/10 → 11+。

---

### T10 镜像谱系统一（P2，与 rust6 一起切换）

**现状**：两谱系（见 1.3）。目标是让仓库 `Dockerfile.rust`（debian:bookworm-slim）成为唯一来源。

**详细步骤**：

1. 用仓库 `Dockerfile.rust` 本地构建 `telegram-archive-rust:9.13.0-test`，跑起 viewer + backup（schedule 空转 10 分钟）：
   - viewer：`/api/health`、i18n 端点 200、登录、搜索、媒体列表、导出。
   - backup：`telegram-archive status` 正常、无缺库报错（ffmpeg/ca-certificates 已在镜像）。
   - 对比 Python viewer 底座镜像里有没有 Debian 底座缺的运行时依赖（记录差距，必要时在 Dockerfile 补）。
2. 差距无法补 → 报告，两谱系保留并在 OPERATIONS.md 写清理由；差距可补 → 进入 rust6 切换。
3. 切换后：NAS 上镜像统一为 `telegram-archive-rust:9.13.0-rust6`（Debian 谱系），旧 python-viewer 底座镜像仅保留用于回滚。

**验证**：两容器冒烟 + 浏览器 smoke 10/10。

---

### T11 交付管线脚本 `deploy-nas.sh`（P2）

**目标**：把 rust5/rust6 发布流程固化为一条命令，支持 `--dry-run` 与失败自动回滚。

**详细步骤**：

1. 新建 `rust/scripts/deploy-nas.sh`，封装第 5 节全部步骤：参数 `TAG`、`--dry-run`；步骤含：
   - 门禁快速检查（fmt/clippy/test 通过才继续）
   - `cargo build --release` → 组装 `tmp/rust-runtime/` → `docker build -t telegram-archive-rust:$TAG`
   - `docker save | gzip | ssh ... gunzip | docker load`
   - 备份 compose.yaml（`compose.yaml.$TAG.bak`）→ `sed` 换 tag → `docker compose up -d`
   - 健康检查（`/api/health`、es.json 200、ERROR 计数）
   - 失败自动：sed 回旧 tag → up -d → 报错退出。
2. `bash -n` + shellcheck 通过；`--dry-run` 全流程走通不打真实 tag。

**验证**：dry-run 输出每一步的命令与实际参数；真跑留到 rust5 发布。

---

### T12 CI 增强（P2，T1 后）

**目标**：CI 覆盖更全、搜索性能有预算护栏。

**详细步骤**：

1. `.github/workflows/rust.yml` 增加：
   - `cargo test`（含 `rust/tests/` 集成测试），保留 `cargo test --lib`。
   - `bash -n` + shellcheck 检查 `rust/scripts/*.sh`。
   - bench 预算步骤：`SKIP_PYTHON=1 SCALE=small bash rust/scripts/bench-viewer.sh`，用环境变量设预算（`BUDGET_SEARCH_P50_MS` 等），超预算退出非 0。
2. `bench-viewer.sh` 增加：`SCALE`（小 fixture，CI 用，目标 <2 分钟生成）、`BUDGET_*` 断言与退出码、结果摘要行。
3. 保持现有 replay 的条件跳过逻辑（fixtures 未提交）。

**验证**：本地模拟 CI 命令全绿；预算在 T1 后的 p50 上设定（比基线宽 1.5x 以上，避免 flake）。

---

### T13 分服务 healthcheck（P2，NAS 触达）

**详细步骤**：

1. compose：backup 服务加 `healthcheck: test: ["CMD", "telegram-archive", "status"]`（成功退出=健康）；viewer 继续用宿主侧 `rust/scripts/healthcheck.sh` 的 `/api/health` 探针（镜像内无 curl）。
2. `OPERATIONS.md` 更新探针表。

**验证**：`docker inspect --format '{{.State.Health.Status}}'` 两容器 healthy。

---

### T14 日志轮转与治理（P2，NAS 触达）

**详细步骤**：

1. compose 两服务加 `logging: driver: json-file, options: {max-size: 50m, max-file: 3}`（或 NAS 已有全局方案则说明并跳过）。
2. 抽查日志无敏感信息（URL/headers/搜索词/scope 不落日志；webhook 路径已保证，复查一次）。
3. `OPERATIONS.md` 记录 `RUST_LOG` 优先、`LOG_LEVEL` 映射（util.rs 已实现）。

**验证**：轮转参数生效（`docker inspect` LogConfig）；脱敏复查清单打勾。

---

### T15 代码健康收尾（P3）

**详细步骤**：

1. 把检索 SQL（`search_count`/`search_messages` 及 helpers）从 `web/public.rs` 下沉到 `db/queries.rs`，public.rs 只留 route 层；加 EXPLAIN 断言单测（防计划回退到全量 join）。
2. 清理说明：`tmp/target-*`（gitignored，可 `rm -rf`，但保留正在使用的）；更新 `rust/MAP.md`、`README.md`、`HANDOFF.md` 的数字与差距清单（搜索/并行下载状态、门禁数字、测试数）。
3. 全门禁最终跑一遍，数字写入文档。

---

### T16 viewer 视频无法播放（P0，用户报告）

**结论（已复现）**：`web/media_routes.rs::gated_file` 的 206 响应头把 `Content-Range` 写成了
`bytes {start}-{end}-{total}`（例如 `bytes 0-651197-651198`），RFC 7233 要求
`bytes {start}-{end}/{total}`（`bytes 0-651197/651198`）。浏览器视频播放器依赖该头做 range/seek，
格式错误会导致 `MEDIA_ELEMENT_ERROR` / 无法播放；图片通常不校验因此不受影响。

**修复**：提取 `content_range_header(start, body_length, total) -> String`，改为 `/` 分隔；
`gated_file` 使用它；加纯函数单测（普通 range、后缀 range、末字节）。

**追加（2026-12-08，视频缩略图）**：`thumbnail` 路由原来只对图片调用 `image::open`，
视频请求最终回退为“发送原始 mp4”（`200 video/mp4`），前端 `<img>` 无法显示，且一次缩略图请求会传输
整段视频。修复：路由统一调用 `crate::media::ensure_thumbnail`（视频走 ffmpeg 抽帧 → WebP），
并让 `media.rs` 的缓存路径/生成实际使用请求的 `size`（200/320/400，之前固定 320）。
验证：本地 `320` 缩略图 `image/webp` 320×180，`200`/`400` 分别 200×113 / 400×225；
生产 rust5 viewer 对 204MB mp4 返回 `image/webp` 85KB，浏览器 `img.naturalWidth=320`。

---

### T17 viewer 内存 / SQLite 池调优（用户报告，2026-12-09）

**证据**：生产 viewer anon 202–287 MB，`VmHWM` 305 MB；5 个 SQLite 连接 ×
`cache_size=-64000`（约 62.5 MiB/连接，合计上限 312.5 MiB）与实测 anon 曲线吻合；
数据库本身仅 ~70 MB，viewer 负载是少量并发读（搜索 count+page 成对）加偶发写。

**修复（最终默认）**：`db/mod.rs` 的 SQLite 池改为 **5 连接**、每连接 **4 MiB** 页缓存
（`DATABASE_SQLITE_POOL_MAX=5`、`DATABASE_SQLITE_CACHE_KIB=4000`，均可运行时覆盖）；
WAL / `synchronous=NORMAL` / `busy_timeout` 不变；PostgreSQL 池不变。
测试断言每个池连接的 `PRAGMA cache_size` 为新值。

**验证**：210k fixture release 基准（3×8 → 5×4）：
search p50 **90.5 → 85.9 ms**、4 并发 p95 **333 → 294 ms**、8 并发 p95 **795 → 664 ms**；
空闲 RSS **80.8 → 55.4 MB**，热态 RSS 93.7 → 101.7 MB，总页缓存仍只有 20 MB。
生产 rust5（3×16）RSS 101.7 MB、docker MEM 106.8 MB；rust6 使用 5×4，待上线后复查。
若后续发现冷查询退化，可回退到 3×16 或 3×8。

**风险/回滚**：纯连接选项，无 schema 变化；回滚两个默认常量或环境变量即可。

---

### T18 视频缩略图并发生成治理（用户报告，2026-12-09）

**问题**：滚动时一屏多个视频同时首次请求缩略图，每个请求各起一个 ffmpeg；10 个并发时
峰值 10 个 ffmpeg，首图 1.8 s，NAS CPU 被抽帧占满。

**修复**：`media.rs` 同 cache key 用 `watch` 合并 leader/follower（缓存命中不占许可）；
全局 `Semaphore` 默认 **2**（`THUMBNAIL_GENERATION_CONCURRENCY`，clamp 1–4）；
ffmpeg 加 `-threads 1 -filter_threads 1`；leader 取消/panic 也会唤醒 follower。

**验证**：10 个不同视频首图 **1832 → 639 ms**，ffmpeg 峰值 **10 → 2**；
同 key 10 并发 **2.53 → 0.64 s**，ffmpeg 峰值 **10 → 1**；坏 mp4 10 并发全部 404，
**1.46 → 0.39 s**；`cargo test --lib` 121 passed。生产 rust6 对 204 MB mp4 缩略图
`image/webp` **85,398 bytes / 48 ms**。

**风险/回滚**：仅限流与合并，无缓存格式变化；设 `THUMBNAIL_GENERATION_CONCURRENCY=1`
可进一步降 CPU，设为 4 恢复更高吞吐。

---

### T19 长聊天滚动窗口化（用户报告，2026-12-09）

**问题**：普通历史分页一直 append；40 页后 DOM 2600 行、JS heap 41 MB，单页 12.8 s，
纯滚动 max 2115 ms。

**修复**：`MESSAGE_WINDOW_LIMIT=400` 滑动窗口；超限时丢最新/最旧端并维护
`hasMoreNewer`/`viewingPinnedWindow`；裁剪前用视口中部锚点保持滚动位置；裁剪后重新
observe `loadNewerSentinel`；视频 still 加 `decoding="async"`。

**验证**（40 页 ≈ 2000 条）：DOM 2600 → **400**，节点 20295 → **3380**，JS heap
41.3 → **18.1 MB**；页首/中位/末 666/3723/12845 → **749/1457/1420 ms**；40 页累计
198.8 → **56.9 s**；long task 225.6 → **54.4 s**；纯滚动 p95 18.6 → **17.2 ms**，
max 2115.8 → **18.3 ms**。`t19-regression.mjs` **93/93**；生产 14 页窗口稳定 ~400 行，
每页约 **1.4 s**，无错误。

**风险**：窗口裁剪可能从 `grouped_id` 中间切断相册，部分成员先排版、补齐后重排；
后续可让 trim 延伸到相册边界。

---

### T20 相册布局对齐 Telegram Android（用户报告，2026-12-09）

**根因**：相册成员按 newest-first `push`，第一格是最新照片；`.album-item { aspect-ratio:1;
max-height:200px }` 又把 3 图跨行格截成 199 px，左下留白；固定 2/3 列网格不按宽高比
自适应，5+ 末行右侧留洞。

**修复**：`albumsByGroupedId` 改 `unshift` 为时间正序；移植 Telegram Desktop
`grouped_layout.cpp`（与 Android `GroupedMessages.calculate` 同族）到
`buildAlbumLayout`：1–4 张手写规则、5+ 穷举 2/3/4 行、每行最多 3 张（竖图为主时限 4）、
最后一张吃掉剩余宽度、2 px 缝、目标高 4/3 宽；渲染改为 `aspect-ratio` 层 +
绝对定位百分比盒子；首项永远左上。

**验证**：9 个 fixture（2/3P/3L/4/5/6/7/8/9）在 1280/390/320 宽全部 PASS；
3 张竖图首项为左高跨 2 行，3 张横图为首项全宽 + 下 2；生产 3 视频相册
`400×339`、IDs 升序、首项左上。截图见 `tmp/player-spec/album-shots/`。

**风险**：文档/音频相册的 Telegram 全宽堆叠分支未移植（当前模板本就把所有成员塞进
网格）；未下载视频无尺寸时回退 1:1；窗口裁剪切断相册时可能瞬时重排。

---

### T21 Lightbox 自定义视频播放器（用户报告，2026-12-09）

**问题**：lightbox 直接使用浏览器原生 `<video controls>`；打开视频后 Space 关闭整个
lightbox，←/→ 切媒体而不是 seek。

**修复**：移除原生 `controls`，新增 Telegram 风格控制层：中央播放/暂停（76 px，手机 64 px）、
底部全宽 seek + 当前/总时长、静音/音量、全屏；播放 3 秒自动隐藏、暂停/缓冲/菜单不隐藏；
单击空白显隐、控制条可见时单击中央播放/暂停；键盘 Space/K/J/L、←/→（全屏内 seek，
非全屏切媒体）、M、F、Esc 先退全屏；`inert` + 焦点回 stage；切段先 pause，关闭时
pause + 清 src + `load()`；错误卡 + Retry；移动端按钮 44×44、隐藏音量滑杆；
新增 11 个 i18n key（四语言）。修复 `isLightboxVideo(null)` 空值崩溃。

**验证**：真实 Vue 快照 + 合并模板 Playwright 9/9：`controls=false`、自动播放、
Space 不关窗、seek 2.5 s、← 回 0、M 静音、音量 0.3、3.4 s 自动隐藏、F 全屏、
Esc 只退全屏、切段错误卡后恢复、图片不渲染视频层；smoke **10/10**。
生产 204 MB mp4：`readyState=4`、duration **212.78 s**、`play=ok`、
Range **206** `bytes 0-1048575/204715427`。

**未做**：倍速/画质/PiP、拖动预览缩略图、长按 Space 临时倍速；
iOS 全屏走 `webkitEnterFullscreen` 原生回退。

---

### T22 播放器双击左右 ±10 s 对齐（用户报告，2026-12-09）

**官方依据**：DrKLO/Telegram `PhotoViewer.java` `canDoubleTapSeekVideo` / `onDoubleTap`：
视频时长 >15 s、控制条可见；左 1/3 −10 s、右 1/3 +10 s、中间不 seek；当前 <1 s 不后跳，
剩余 ≤10 s 不前跳；到 0/duration clamp；`lastPhotoSetTime >=500 ms`。

**实现**：`index.html` 增加 300 ms 双击仲裁（单击延迟执行）、三等分区域、`−10s/+10s`
提示、`touch-action: manipulation` 防缩放；滑动/长按/按钮区域不 seek。

**验证**：双击专项 **51/51**（桌面 + 390×844 hasTouch）；smoke **10/10**；既有播放器回归
全项；T19 回归 **93/93**；回放 body **1,509,079 bytes**。报告 `tmp/player-doubletap/REPORT.md`。

> 后续待办（B1–B10：skip_reason、游标、listener、下载按钮/优先下载/边下边播、运维安全）
> 见 [`rust/BACKLOG.md`](BACKLOG.md)。

---




## 5. 集成与发布流程（rust5 / rust6）

每轮发布都走同一流程。**只有第 5 节允许重建 `rust/target/release` 与触达 NAS。**

```bash
cd /home/hsy/project/nas/telegram-archive

# 1. 工作树检查：git status 确认没有意外改动；python/ 与 tests/ 无任何改动
git status --short | grep -v '^??' | grep -v 'i18n\|templates/index.html' || true

# 2. 全门禁（release 目标）
cd rust
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --lib
CARGO_BUILD_JOBS=20 cargo build --release --bin telegram-archive
cd ..
rust-anything gate rust/message-utils-rs
rust-anything app replay . --build "$PWD/rust/target/release/telegram-archive"      # 28/28
rust-anything app replay tmp/http-replay --build "$PWD/rust/scripts/replay-viewer.sh" # 37/37
bash rust/scripts/cli-parity.sh && bash rust/scripts/db-http-parity.sh
python3 rust/scripts/export-parity.py && bash rust/scripts/pg-parity.sh
bash rust/scripts/realtime-pg-test.sh
node tests_browser/smoke.mjs
# pytest shim 命中项（见 3.3）

# 3. 镜像组装（rust5 沿用 python-viewer 底座；rust6 按 T10 换 Debian 底座）
rm -rf tmp/rust-runtime/web && cp -a telegram_archive/web tmp/rust-runtime/web
cp -f rust/target/release/telegram-archive tmp/rust-runtime/telegram-archive
docker build -t telegram-archive-rust:9.13.0-rust5 tmp/rust-runtime

# 4. 推送到 NAS 并切换
docker save telegram-archive-rust:9.13.0-rust5 | gzip -1 | \
  ssh -p 2222 -i ~/.ssh/id_ed25519_nas -o IdentitiesOnly=yes -o BatchMode=yes \
  root@192.168.31.28 'gunzip | docker load'
ssh ... root@192.168.31.28 '
  cd /data/dockge/stacks/telegram-archive
  cp -f compose.yaml compose.yaml.rust4.bak
  sed -i "s#telegram-archive-rust:9.13.0-rust4#telegram-archive-rust:9.13.0-rust5#g" compose.yaml
  docker compose up -d'

# 5. 上线检查（全部通过才算成功）
#    /api/health → {"status":"ok"...}
#    /static/i18n/es.json → 200；首页 1433809 字节
#    docker logs telegram-backup：ERROR 计数 0；PARALLEL_DOWNLOAD 警告按 T2 状态
#    cursor 推进 + media 计数 + .part 列表 + 下载速率
#    docker stats 无 OOM

# 6. 回滚（任何一步失败）：
#    ssh ... 'cd /data/dockge/stacks/telegram-archive && sed -i "s#rust5#rust4#g" compose.yaml && docker compose up -d'
#    数据面：媒体只增不删；DB 快照 telegram_backup.pre-rust.db 在 /data2/.../backups/
```

发布后 24 小时内复查：ERROR=0、媒体补录速率、搜索 p50（线上近似即可）。

---

## 6. 附录

### 6.1 标准门禁命令块（原样见 3.3）

### 6.2 常用命令速查

```bash
# 构建（每卡私有 target）
CARGO_TARGET_DIR=tmp/target-tN cargo build --bin telegram-archive
# 单测
CARGO_TARGET_DIR=tmp/target-tN cargo test --lib
# 基准复测
bash rust/scripts/bench-viewer.sh          # 需要 python3；SKIP_PYTHON=1 仅 Rust
# Python viewer 起本地（parity 用）
cd /home/hsy/project/nas/telegram-archive && BACKUP_PATH=tmp/<card>/align-data/backups \
  VIEWER_USERNAME=admin VIEWER_PASSWORD=testpass ./tmp/ta-venv/bin/python -m uvicorn \
  telegram_archive.web.main:app --host 127.0.0.1 --port 8991
# Rust viewer 起本地
BACKUP_PATH=tmp/<card>/align-data/backups TA_ASSETS_DIR=telegram_archive/web \
  tmp/target-tN/debug/telegram-archive serve --port 8992
# 生产日志抽查（NAS）
docker logs --tail 200 telegram-backup | grep -cE " ERROR |panic"
```

### 6.3 本次涉及的环境变量对照

| 变量 | 默认 | 状态 | 任务 |
|---|---|---|---|
| `PARALLEL_DOWNLOAD_ENABLED` | false | 已解析，警告「不支持」 | T2 |
| `PARALLEL_DOWNLOAD_MIN_SIZE_MB` | 20 | 同上 | T2 |
| `PARALLEL_DOWNLOAD_CONNECTIONS` | 4 | 同上 | T2 |
| `PARALLEL_DOWNLOAD_PART_SIZE_KB` | 512 | 已解析 | T2 |
| `REACTION_RESWEEP_DAYS` | 0 | 警告「不支持」 | T4 |
| `REACTION_RESWEEP_MAX_PER_CHAT` | 500 | 警告 | T4 |
| `REACTION_RESWEEP_BATCH_DELAY_SECONDS` | 2.0 | 警告 | T4 |
| `DOWNLOAD_CHAT_DESCRIPTION` | false | 警告 | T5 |
| `TELEGRAM_PROXY_TYPE` | socks5 | mtproxy 解析期拒绝 | T7 |
| `RUST_LOG` / `LOG_LEVEL` | info | 已实现（RUST_LOG 优先） | T14 |
| `MEDIA_FLOOD_SLEEP_THRESHOLD` / `MAX_FLOOD_*` / `BACKOFF_*` | 见 config | 已对齐，勿动 | — |

### 6.4 历史陷阱清单（每卡开始前重读）

- 共享 fixture 被运行中的 viewer 写入 → status size_bytes 断言漂移 → 一律私有副本。
- `01-index.body` 与当前 i18n 首页必须一致（1433809 字节），改模板必须重抓更新。
- 并发 cargo 共用一个 target 会锁死 → 每卡 `CARGO_TARGET_DIR`。
- 检索 SQL 双后端（SQLite/PG）必须同语义，schema diff 必须 0。
- 下载路径不得自建第二个洪水退避；`FLOOD_WAIT` 一律上抛给 `connection.rs` 单一预算。
- `grammers proxy` feature 已启用（Cargo.toml:35）；`rust/MAP.md` 旧句子待修（T7）。
- Python 代码禁改；媒体下载禁关；不 commit/push；生产库不做实验性 DDL。

### 6.5 任务状态表（执行中维护）

| ID | 主题 | 状态 | 执行者 | 结果摘要 | 文档落点 |
|---|---|---|---|---|---|
| T1 | 搜索两阶段 | 已完成（rust5 viewer 已上线） | subagent + orchestrator | p50 158ms；benchmark/lighthouse 与 Python 逐字节一致 | `tmp/t1/` |
| T2 | 并行下载 | 已实现并部署（实网吞吐待观察） | subagent | 生产 env true/2 连接已启用；无 ERROR/flood | `tmp/t2/` |
| T3 | DB 慢查询 | 已实现并部署（周期复查中） | subagent | 当前日志 slow statement 0；pg-parity 38/38 | `tmp/t3/` |
| T4 | reaction resweep | 未开始 | | | `tmp/t4/` |
| T5 | chat description | 未开始 | | | `tmp/t5/` |
| T6 | folder 快照 | 未开始 | | | `tmp/t6/` |
| T7 | MTProxy | 未开始 | | | `tmp/t7/` |
| T8 | drain/gap-fill 时序 | 未开始 | | | `tmp/t8/` |
| T9 | i18n 测试 | 未开始 | | | — |
| T10 | 镜像统一 | 未开始 | | | — |
| T11 | deploy-nas.sh | 未开始 | | | — |
| T12 | CI 增强 | 未开始 | | | — |
| T13 | healthcheck | 未开始 | | | — |
| T14 | 日志轮转 | 未开始 | | | — |
| T15 | 收尾 | 未开始 | | | — |
| T16 | viewer 视频无法播放 | 已完成（rust5 viewer 已上线） | orchestrator | `Content-Range` 修正；生产 206 `bytes 0-204715426/204715427`；视频缩略图改为 ffmpeg WebP，生产 `image/webp` 320×180 | `tmp/video-debug/` |
| T17 | viewer 内存/SQLite 池 | 已完成（rust6 viewer 已上线） | orchestrator | 5×64MiB → 5×4MiB（可覆盖）；rust5 实测 RSS 101.7MB、docker MEM 106.8MB、search p50 68ms；rust6 部署后待记新值 | `tmp/agent-mem-telegram/`、`tmp/bench-5x4/` |
| T18 | 视频缩略图并发生成 | 已完成（rust6 viewer 已上线） | subagent + orchestrator | 同 key 合并 + 全局 2 并发 + ffmpeg 单线程；首图 1832→639ms，ffmpeg 10→2；test 121 | `tmp/t18/` |
| T19 | 长聊天滚动窗口化 | 已完成（rust6 viewer 已上线） | subagent + orchestrator | 400 行窗口；DOM 2600→400、heap 41.3→18.1MB、纯滚动 max 2115→18ms；回归 93/93 | `tmp/t19/` |
| T20 | 相册布局对齐 Telegram | 已完成（rust6 viewer 已上线） | subagent + orchestrator | 时间正序 + Telegram 几何；9 相册 1280/390/320 全 PASS；生产 3 图 400×339 首项左上 | `tmp/album-analysis/` |
| T21 | lightbox 自定义视频播放器 | 已完成（rust6 viewer 已上线） | subagent + orchestrator | 自定义控件/键盘/全屏/错误态；生产 204MB `readyState=4`、Range 206；smoke 10/10 | `tmp/player-spec/`、`tmp/prod-verify/` |
| T22 | 双击左右 ±10s | 已完成（rust7 viewer 已上线） | subagent + orchestrator | 官方 PhotoViewer 规则；专项 51/51；smoke 10/10；T19 93/93；body 1,509,079；生产 204MB 实测通过 | `tmp/player-doubletap/` |
