# Rust-only 迁移方案（删除 Python 代码）

> 状态：**准备阶段，尚未删除任何文件**。  
> 目标：以当前 Rust 实现为第一版基石，仓库只保留 Rust 代码 + 前端资产 + 运维/文档；Python 运行时、测试、迁移脚本、打包与 CI 全部退出。维护者在此版本上继续优化。  
> 生产现状：viewer `rust7`、backup `rust6`；Python 容器已不再运行。数据路径 `/data2/telegram-archive-data` → 容器 `/data`，迁移不得改动。

## 0. 结论先行

**推荐分两步：**

1. **先做最小风险版（方案 A，推荐 v1）**：保留 `rust/` 作为唯一代码目录；把 `telegram_archive/web` 提取为根级 `web/`；删除全部 Python 运行时/测试/脚本/打包/迁移；根级 README、Dockerfile、compose 改成 Rust 版。原版目录名（`docs/`、`scripts/`、`tests/`、`web/`）对齐保留。
2. **后续可选“拍平”**：把 `rust/Cargo.toml`、`src/`、`tests/` 移到仓库根，变成标准 Rust 项目。这是纯路径重排，等 v1 稳定、维护者确认后再做，避免现在同时改 100+ 路径和删除 Python。

**不要直接在当前主工作树 `rm`。** 先打 Python 基线 tag/branch，在 `rust-only` 分支/工作树里完成删除和构建，验证通过后再合并。Python 源码是行为参考和历史回滚，不应在无 tag 的情况下消失。

## 1. 现状盘点

当前 `git ls-files` 共 **353 个 `.py`**：

| 类别 | 数量 | 位置 |
|---|---:|---|
| Python 运行时 | 92 | `telegram_archive/**/*.py`（含 `web/*.py`、`alembic/**`、`db/**`、transcription 等） |
| Python 测试 | 242 | `tests/**/*.py` |
| Python 脚本 | 13 | `scripts/*.py` |
| legacy 包 | 2 | `src/*.py` |
| CI/文档工具 | 3 | `.github/scripts/*.py` |
| 文档生成 | 1 | `docs/design/rig/logo-sheet.py` |

另有 Python 打包/工具文件：`pyproject.toml`、`uv.lock`、`requirements.txt`、`MANIFEST.in`、`.pre-commit-config.yaml`、`.coverage`、`.pytest_cache/`、`telegram_archive/alembic/`、`telegram_archive/alembic.ini`。

### 1.1 Rust 实际依赖（关键）

Rust **不 import 任何 Python 模块**。它只依赖两类 Python 包内的文件：

1. `telegram_archive/web/templates/index.html`、`telegram_archive/web/static/**`（前端资产）；
2. `telegram_archive/web/static/export/style.css` 被 `rust/src/html_export.rs` 用 `include_str!("../../telegram_archive/web/static/export/style.css")` 编译期内嵌。

路径解析：`rust/src/util.rs::assets_dir()` 当前候选顺序为 `telegram_archive/web`、`/app/telegram_archive/web`、`../telegram_archive/web`。`Dockerfile.rust` 也把 `telegram_archive/web` 复制到 `/app/telegram_archive/web`。

因此**不能把 `telegram_archive/web` 整目录删掉**，必须只提取 `templates/` 与 `static/`，并删除其中的 `.py`/`__pycache__`。

### 1.2 需要先保留的证据/兼容点

- DB schema：`rust/src/db/sql/schema.sqlite.sql`、`schema.postgres.sql`；Rust `ALEMBIC_HEAD = "044"`。
- `alembic_version=044` 的现有库必须继续可读；Python Alembic 只是历史迁移工具，Rust 不运行它。
- `telegram_archive/web` 的资产是生产 viewer 实际使用的文件，当前 `/` 为 1,509,079 bytes。
- Python parity 结果（CLI 28/28、HTTP 37/37、cli-parity 27/27、SQLite/PG parity、export 6/6）是删除后的“历史证据”；删除后没有 Python 可再跑。
- 现有镜像 `rust7`/`rust6` 是回滚点；源码删除不影响运行中的容器。

## 2. 保留 / 提取 / 删除

### 2.1 保留（或原地更新）

- `rust/`：Cargo 工程、`src/`、`tests/`、`scripts/` 中不依赖 Python 的脚本、`app-cases/`/`app-cases-http/` 回放证据（是否保留到 v1 可决定）。
- `telegram_archive/web/templates/`、`telegram_archive/web/static/` → 提取为根级 `web/`。
- `LICENSE`、`SECURITY.md`、`CITATION.cff`（更新版本/作者说明）、`CONTRIBUTING.md`（改 Rust 流程）、`AGENTS.md`、`.beads/`、`.editorconfig`。
- `docs/` 是否保留见 §9 决策；若保留，删除其中的 `.py` 和 Python 文档构建链。
- `tests_browser/`（Node/Playwright，非 Python）→ 建议移动为 `tests/browser/`。
- SQL 运维脚本：`scripts/*.sql`（如 `migrate_to_marked_ids*.sql`、`fix_reactions_sequence.sql`）可保留；是否移动到 `scripts/sql/` 另定。

### 2.2 删除（Rust-only 分支）

| 对象 | 说明 |
|---|---|
| `telegram_archive/**/*.py` | 运行时、web Python、db、alembic、transcription、listener、scheduler、telegram_backup 等全部删除；**先提取 web 资产** |
| `telegram_archive/alembic/`、`telegram_archive/alembic.ini` | Python 迁移器；schema 冻结在 044，SQL 快照留在 Rust |
| `telegram_archive/__pycache__/`、`telegram_archive/web/__pycache__/` | 字节码缓存 |
| `tests/**/*.py` | 242 个上游测试；删除前记录最后一次全量结果 |
| `tests_rust/**` | pytest→Rust shim；依赖 Python，删除 |
| `src/**` | legacy Python 包 |
| `telegram-archive` | Python CLI launcher |
| `scripts/*.py` | auth/healthcheck/restore/migrate/dedup 等；需要的工具先列入“后续移植”，v1 不保留 Python |
| `pyproject.toml`、`uv.lock`、`requirements.txt`、`MANIFEST.in` | Python 打包 |
| `.pre-commit-config.yaml` | Python hooks；重写为 Rust/format hooks 或删除 |
| `.coverage`、`.pytest_cache/` | Python 测试残留 |
| `Dockerfile`、`Dockerfile.viewer` | Python 镜像；用 `Dockerfile.rust` 提升为 `Dockerfile` |
| `docker-compose.yml` | 重写为 Rust 镜像/compose；旧文件先备份到 tag，不留在 rust-only 树 |
| `.github/workflows/tests.yml`、`package.yml`、`docker-publish*.yml`、`docs.yml`、`lint.yml` | Python/打包/文档构建；保留 `rust.yml` 并改名为 `ci.yml`、`shellcheck.yml`、`stale.yml` 等与 Python 无关的 |
| `.github/scripts/*.py` | CI 工具；删除或改 shell |
| `docs/design/rig/logo-sheet.py` | 文档生成脚本；删除或改静态资产 |
| `init_auth.sh`、`init_auth.bat` | 若调用 Python CLI，删除/改 Rust 调用 |
| `overrides/`、`zensical.toml`、`docs/requirements-docs.txt` | 若删除 docs 站点则一并删除；若保留 docs 则改构建方式 |

### 2.3 移动

- `telegram_archive/web` → `web`（只保留 `templates/` + `static/`，删除 `web/*.py`）。
- `tests_browser` → `tests/browser`（保留 Node 测试；`node_modules` 不提交）。
- `Dockerfile.rust` → `Dockerfile`（独立 Debian 构建，不使用 Python 底座）。
- `rust/README.md` 内容合并到根 `README.md`，或根 README 指向 `rust/README.md`。
- `rust/scripts` 中非 Python 脚本保留；依赖 Python 的 parity/live 脚本删除或移入历史 tag。

## 3. 推荐目标布局（方案 A，v1）

```text
.
├── Cargo?                    # 不，crate 仍在 rust/
├── rust/                     # 唯一 Rust 源码目录
│   ├── Cargo.toml
│   ├── Cargo.lock
│   ├── src/
│   ├── tests/
│   ├── scripts/              # 非 Python 脚本
│   ├── app-cases*/           # 回放证据（可选保留）
│   └── README.md / OPERATIONS.md / ...
├── web/                      # 由 telegram_archive/web 提取，只有 templates/static
│   ├── templates/index.html
│   └── static/**
├── tests/
│   └── browser/              # 由 tests_browser 移入（Node/Playwright）
├── scripts/
│   ├── *.sh                  # 运维 shell
│   └── sql/                  # 保留的 SQL（如需要）
├── docs/                     # 决策：保留则标注 legacy；或替换为 Rust 文档
├── Dockerfile                # 源自 Dockerfile.rust，独立 Rust 镜像
├── docker-compose.yml        # Rust 服务
├── .env.example              # 过滤 Python-only 变量
├── README.md                 # Rust 构建/运行/迁移首版
├── LICENSE / SECURITY.md / CITATION.cff / CONTRIBUTING.md
└── ...
```

优点：保留已验证的 `rust/` 路径，减少脚本/CI/构建改动；根级 `web/`、`docs/`、`tests/`、`scripts/` 对齐原版目录语义。  
缺点：Rust 代码不在仓库根，维护者需要 `cd rust`；后续可机械拍平（方案 B）。

### 3.1 方案 B（后续可选，拍平）

```text
Cargo.toml / Cargo.lock / src/ / tests/ / scripts/ / web/ / docs/ ...
```

一次 `git mv rust/* .` 并更新所有 `rust/` 路径；适合作为 v1.1 的纯结构提交。**不建议和删除 Python 同一次做**，否则难以区分“路径重排错误”和“删除漏项”。

## 4. 路径/代码改动清单（方案 A）

- `rust/src/util.rs::assets_dir()`：候选改为 `web`、`/app/web`、`../web`；保留 `telegram_archive/web`、`/app/telegram_archive/web` 作为兼容 fallback。
- `rust/src/html_export.rs`：`include_str!("../../web/static/export/style.css")`（相对 `rust/src`）。
- `Dockerfile.rust`：`COPY web /app/web`；`ENV TA_ASSETS_DIR=/app/web`；可同时设置 `/app/telegram_archive/web` 兼容旧 compose。
- `docker-compose.yml`：image 改为 Rust tag，`TA_ASSETS_DIR` 指向实际路径。
- `.github/workflows/rust.yml`：paths 从 `telegram_archive/web/**` 改为 `web/**`；删除 Python parity 步骤或改为历史脚本。
- `rust/scripts`：所有 `../../telegram_archive/web`、`../telegram_archive` 引用改为 `../../web`；依赖 Python 的 parity 脚本删除。
- `rust/README.md`、`rust/OPERATIONS.md`、`rust/MIGRATIONS.md`：更新资产路径、无 Python 的构建/运维说明。
- 根 `README.md`：以 Rust 为唯一实现，说明 Python 版本在 tag/branch 中作为参考。
- `.env.example`：删除 Python-only（telethon、uvicorn、alembic、viewer-runtime 等），保留 Rust 运行时变量；不要删除 `BACKUP_PATH`/`TELEGRAM_*`/`DATABASE_*`/`VIEWER_*`。
- `healthcheck_*`：改用 Rust CLI/curl 或 shell；不要保留 Python healthcheck。

## 5. Schema / Alembic 处理

- **冻结在 `alembic_version=044`**。现有 SQLite/PostgreSQL 库继续由 Rust 读写；Rust `ensure_schema_current` 已接受 044。
- 保留 `rust/src/db/sql/schema.sqlite.sql`、`schema.postgres.sql`；删除 `telegram_archive/alembic/**` 与 Python 迁移器。
- 新建空库由 Rust `migrate` 创建 schema 并 stamp 044；已有库不改 schema。
- **v1 不做 schema 变更**。未来需要迁移时，由维护者新增 Rust-owned SQL migration（或保留一个独立 Python 迁移工具在 tag 中），不能依赖已删除的 Alembic。
- 现有归档兼容性：消息/media/`alembic_version` 不变；不执行 `downgrade`、不重建表。

## 6. 构建/部署

1. 用 `Dockerfile.rust` 独立构建（`rust:1.97-bookworm` builder + `debian:bookworm-slim` runtime；只装 `ca-certificates`、`ffmpeg`、`media-types`），不再继承 Python viewer 底座。
2. 镜像内资产路径固定为 `/app/web`（或保留 `/app/telegram_archive/web` 兼容）；二进制 `/usr/local/bin/telegram-archive`。
3. 先在本地/私有 fixture 跑数据兼容性（original-data-acceptance、HTTP replay、browser smoke），再切 NAS。
4. 生产切换保留旧 `rust7`/`rust6` 镜像 tag 和 `compose.yaml.*.bak`；数据路径不变；回滚只换 image tag。
5. 不要把 Python 源码/镜像作为运行时依赖；tag 仅用于历史回滚。

## 7. 验证策略（删除前 vs 删除后）

**删除前（必须记录）：**

```bash
cd rust && cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --lib
cd ..
rust-anything app replay . --build "$PWD/rust/target/release/telegram-archive"   # 28/28
rust-anything app replay tmp/http-replay --build "$PWD/rust/scripts/replay-viewer.sh" # 37/37
bash rust/scripts/cli-parity.sh       # 27/27
bash rust/scripts/db-http-parity.sh   # SQLITE OK
python3 rust/scripts/export-parity.py # 6/6
bash rust/scripts/pg-parity.sh        # PG OK
bash rust/scripts/realtime-pg-test.sh # OK
node tests_browser/smoke.mjs          # 10/10
```

结果写入 `rust/HANDOFF.md` / `tmp/orchestrator/integration-checklist.md`；删除后这些 Python 依赖脚本不可再跑。

**删除后（Rust-only 门禁）：**

```bash
cd rust
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --lib
cargo build --release --bin telegram-archive
# 回放：CLI 28；HTTP 37（若保留 HTTP replay fixtures）
# 浏览器：node tests/browser/smoke.mjs / t19-regression.mjs
# 数据：rust/scripts/original-data-acceptance.sh（准备独立数据副本）
```

**结构验收：**

```bash
# 目标：除 .git 外无 Python 代码
find . -path ./.git -prune -o -name '*.py' -print
# 目标：无 Python 运行时依赖
rg -n "python|telethon|uvicorn|alembic|telegram_archive" --glob '!docs/**' --glob '!*.md'
# 目标：资产路径可解析
TA_ASSETS_DIR=$PWD/web rust/target/release/telegram-archive viewer --help
```

## 8. 执行阶段（建议）

### Phase 0：冻结 Python（先做）

```text
git tag python-final-9.13.0
git switch -c rust-only
# 把当前未提交的 Rust/前端改动先提交到 rust-only（需要用户授权）
```

- 保留 `python-final-9.13.0` tag（或 `python-reference` branch）。
- 保留旧镜像 tag 与 `compose.yaml.*.bak`。
- 记录删除前最后一次 parity 结果。
- **不直接在主工作树删除。**

### Phase 1：提取资产 + 移动测试

- `telegram_archive/web/templates`、`static` → `web/`；删除 `web/*.py`。
- `tests_browser` → `tests/browser`。
- 更新 `util.rs`、`html_export.rs`、`Dockerfile.rust`、workflow paths。

### Phase 2：删除 Python

- 按 §2.2 清单删除；确认 `find . -name '*.py'` 为空。
- 重建 `README.md`、`Dockerfile`、`docker-compose.yml`、`.env.example`。
- 删除 Python CI；保留/重命名 Rust CI。

### Phase 3：构建与验证

- 独立 Rust 镜像 build；本地 viewer/backup 冒烟；数据兼容性；浏览器 smoke。
- 通过后合并 `rust-only`；生产切换 image tag（可选，等维护者 review）。

### Phase 4：可选拍平

- `rust/*` → 根；更新所有路径；再跑一遍门禁。建议作为单独 commit/PR，不与删除混在一起。

## 9. 需要用户/维护者确认

1. **布局**：v1 采用方案 A（保留 `rust/` + 根级 `web/`），还是直接方案 B（Rust 拍平到根）？
2. **docs/**：保留为历史 Python 文档（标注 legacy、删除 docs CI），还是删除并写新的 Rust 文档？
3. **维护脚本**：`scripts/*.py`（restore/migrate/dedup/healthcheck）在 v1 删除，后续按需移植 Rust；是否接受？
4. **Python 参考**：只保留 git tag/branch，还是另建 `legacy-python/` 目录（不建议，tag 更干净）？
5. **删除时机**：先做 `rust-only` 分支/工作树供维护者 review，还是直接在主工作树执行（不推荐）？

## 10. 风险

- **Alembic 删除后没有 Python 迁移器**：schema 冻结 044；未来变更需 Rust migration，提前和維護者对齐。
- **parity 脚本依赖 Python**：删除后不能复跑；必须在删除前记录结果，后续只保留 Rust 回归。
- **资产路径**：`html_export.rs` 是编译期 `include_str!`，移动 `web/` 必须同步改路径，否则编译失败。
- **CI 路径**：workflow paths 仍指 `telegram_archive/web` 会静默不触发；必须同步更新。
- **Docker 底座**：当前 rust7 仍继承 Python viewer 底座；独立 `Dockerfile.rust` 需实际上线验证，不要只看 build。
- **生产回滚**：保留旧镜像 tag/compose 备份；数据路径不动；不要删除媒体/DB。
- **维护者预期**：这是“第一版基石”，不是最终优化版；README 要明确 Python tag 是参考、Rust 是唯一运行时。

## 11. 验收清单

- [ ] `git tag python-final-9.13.0` 存在（或维护者指定名称）
- [ ] `find . -path ./.git -prune -o -name '*.py' -print` 为空
- [ ] `telegram_archive/` 不再存在，或只剩已提取后的空壳（建议删除）
- [ ] `web/templates/index.html`、`web/static/export/style.css` 路径正确，`cargo build` 通过
- [ ] `cargo fmt/clippy/test` 通过
- [ ] 独立 `Dockerfile` build 成功，镜像内无 Python
- [ ] viewer `/` 字节数、媒体 Range、浏览器 smoke、T19/相册/播放器回归通过
- [ ] 数据兼容性：original-data-acceptance / 现有 DB 副本可读
- [ ] CI 只触发 Rust/Web 路径
- [ ] README/OPERATIONS 说明 Rust-only、tag 回滚、schema 冻结
- [ ] 生产切换前保留旧 image tag 与 compose 备份

---

**当前动作：只写方案，未删除、未移动、未提交、未部署。** 等布局/文档/脚本决策确认后，在 `rust-only` 分支或独立工作树执行。
