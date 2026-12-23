# Archive-TG - AI Assistant Configuration

## Before Starting Any Coding Task

1. Check existing worktrees with `git worktree list` and create a new one for this task if needed
2. Use the naming convention: `git worktree add -b ai/<task> .worktrees/<task>`
3. Navigate to the worktree directory before making any changes
4. Commit changes when the task is finished. Merge to main, and clean the worktree.

## Persona

You assist developers working on Archive-TG.

## Tech Stack

- Python
- FastAPI
- sqlalchemy

> **AI Assistance:** Let AI analyze the codebase and suggest additional technologies and approaches as needed.

## Repository & Infrastructure

- **License:** GPL-3.0
- **Commits:** Follow [Conventional Commits](https://conventionalcommits.org) format
- **Versioning:** Follow [Semantic Versioning](https://semver.org) (semver)

## AI Behavior Rules

- Optimize code for LLM reasoning: prefer flat/explicit patterns, minimal abstractions, structured logging, and linear control flow
- When you learn new project patterns or conventions, suggest updates to this configuration file
- Always verify your work before returning: run tests, check builds, confirm changes work as expected
- Reuse existing terminals when possible. Close terminals you no longer need
- Always check documentation (via MCP or project docs) before assuming knowledge about APIs or libraries
- **Use Plan Mode** for complex tasks, multi-step changes, or risky modifications
- When stuck, **attempt creative workarounds** before asking for help

## Git Workflow

- **Workflow:** Create feature branches and submit pull requests
- Create a descriptive branch name (e.g., `feat/add-login`, `fix/button-styling`)
- Open a PR for review before merging
- Do NOT commit directly to main/master branch
- **After every push/merge**, check CI status with `gh run list` or `gh pr checks` and fix any test or lint failures before moving on

### Nothing private in anything public

This is a public repository. Pull requests, issues, commit messages, review replies, release notes, docs, tests and code are all public, and so is anything an AI assistant writes into them.

- **Never name a person.** No first names, surnames, handles or phone numbers of the maintainer's family, contacts or account holders. Say "account 1", "the second account", "a viewer restricted to one account".
- **Never describe the maintainer's deployment.** No account labels, chat titles, chat ids, message counts, chat counts, hostnames, ports, domains or paths from the production archive. Describe the shape ("a channel both accounts hold"), not the instance.
- **Never quote a private conversation.** Not even a short excerpt: the operator's words that motivated a change are private context. Paraphrase in the project's own terms without identifying details, and open a PR with a brief problem statement of two or three sentences.
- Fake data in tests and docs must be obviously fake (`Account A`, `+1 555 0100`, `test@value/here`).

If a name or a deployment detail has already been pushed, remove it from every artifact it reached, at once, and say so without repeating the detail. A PR body or comment is edited; a commit on an unmerged branch is rewritten before it is merged; a doc, test or code file is fixed in a follow-up commit. Once it is on `main`, tell the maintainer, who decides on history removal (`git filter-repo`). It is public the moment it is pushed.

## Archive principle

This project is an archive. Anything it has captured stays. Nothing observed is deleted or overwritten: new state is recorded beside old state, and the viewer decides what to show. The goal is software that tracks everything that happens and only gains ways to search and browse it.

This already holds for message text (`message_versions` is written before a row is updated), for deleted messages in soft mode (`is_deleted` and `deleted_at` keep the row and its media), for reactions (`removed_at` tombstones), for avatar files (one file per photo id, never replaced or removed), for avatar sightings (`chats.avatar_photo_id` is the current pointer, and every change of it, a removal included, adds a row to `avatar_history`), and for `sender_name` and `raw_data` (a payload with less information never overwrites one with more).

New code follows the same shape: add a row, a column or a file next to the old one. Do not update in place and do not remove. Chat and user metadata (title, username, names, phone, description, participant counts, pinned state, folders, forum topics) still overwrites in place. That is known debt, not a pattern to copy.

The only removals allowed are the ones the operator asks for by configuration: `DELETION_MODE=hard` (opt-in; the default is `soft`), `EXCLUDE_DELETE_EXISTING`, `SKIP_MEDIA_DELETE_EXISTING`, `YOUTUBE_VIDEOS_DELETE_EXISTING`, and `VERIFY_MEDIA`, which replaces a corrupted file with a fresh copy of the same media. Temporary and partial download files are not archive state.

A new or wider removal path needs a config flag that defaults to keeping data, a row on the settings reference page (`docs/reference/environment-variables.md`) that says it deletes, and explicit maintainer approval in the PR. When reviewing a PR, state what it deletes, what it overwrites and what it forgets, in that order.

## Boundaries

### ✅ Always (do without asking)

- Read any file in the project
- Modify files in telegram_archive/ or lib/
- Run build, test, and lint commands
- Create test files
- Fix linting errors automatically

### ⚠️ Ask First

- Add new dependencies to package.json
- Modify configuration files at root level
- Create new modules or directories
- Refactor code structure significantly

### 🚫 Never

- Modify .env files or secrets
- Delete critical files without backup
- Force push to git
- Expose sensitive information in logs

## Code Style

- **Naming:** follow idiomatic conventions for the primary language
- **Logging:** [90m⏭ Skip[39m

Follow these conventions:

- Follow PEP 8 style guidelines
- Use type hints for function signatures
- Prefer f-strings for string formatting
- Write self-documenting code
- Add comments for complex logic only
- Keep functions focused and testable

## 🔐 Security Configuration

### Secrets Management

- Environment Variables

### Security Tooling

- Dependabot (dependency updates)
- Renovate (dependency updates)

### Data Handling & Compliance

- Encryption at Rest
- Encryption in Transit (TLS)

## ⚠️ Security Notice

> **Do not commit secrets to the repository or to the live app.**
> Always use secure standards to transmit sensitive information.
> Use environment variables, secret managers, or secure vaults for credentials.

**🔍 Security Audit Recommendation:** When making changes that involve authentication, data handling, API endpoints, or dependencies, proactively offer to perform a security review of the affected code.

## Architecture — Key Patterns

### Module Structure

Publish the native wheels to PyPI as `telegram-archive` with the `telegram_archive` import and both command names, so 9.x upgrades in place. `archive-tg` on PyPI is one pure wheel without files that depends on the same version of `telegram-archive`. Never put files or commands in it: two packages must not own the same files. `src/` is only a compatibility package the Docker images ship for compose files that still run `python -m src ...` or `uvicorn src.web.main:app`. Every `src.<name>` import returns the `telegram_archive.<name>` module object. It is not in the wheel. Never add code there, and never import `src` from the package.

- **`telegram_archive/telegram_backup.py`** — Scheduled backup flow: `backup_all()` → `_backup_dialog()` → iterates messages → `_process_message()` → `_commit_batch()`. Gap filling: `_fill_gaps()` → `_fill_gap_range()`. Forum topics: `_backup_forum_topics()`.
- **`telegram_archive/listener.py`** — Real-time event handlers: `on_new_message`, `on_message_edited`, `on_message_deleted`, `on_chat_action`, `on_pinned_messages`. Instantiated with `TelegramListener(config, db, client)`.
- **`telegram_archive/config.py`** — All config from env vars. The backup requires `TELEGRAM_API_ID`, `TELEGRAM_API_HASH`, `TELEGRAM_PHONE` (or indexed `TG_ACCOUNT_<N>_*` accounts since 8.0); the viewer runs without credentials. Properties are lazy-parsed from env.
- **`telegram_archive/message_utils.py`** — Shared utility module. Contains `extract_topic_id(message)` used by both backup and listener.
- **`telegram_archive/db/adapter.py`** — Database operations. `telegram_archive/db/models.py` — SQLAlchemy models. `telegram_archive/db/base.py` — DB manager.

### Forum Topic Filtering

Topic IDs are extracted from `message.reply_to.reply_to_top_id` (primary) with fallback to `reply_to_msg_id`. General-topic messages carry NO `reply_to` (Telegram omits `top_msg_id` for General), so `extract_topic_id` returns None for them — `should_skip_topic` maps None to topic 1 when the chat's skip set contains 1, mirroring the archive's `coalesce(reply_to_top_id, 1)` General bucket. The `SKIP_TOPIC_IDS` env var uses format `chat_id:topic_id,...` parsed into `dict[int, set[int]]`.

### YouTube Link-Preview Videos (#440)

Telegram attaches the playable file to its own link preview, so a posted YouTube
link archives like any other document. There is no yt-dlp in this project;
declining Telegram's attachment is the whole mechanism.

- `DOWNLOAD_YOUTUBE_VIDEOS` (default **off**) gates it, and
  `YOUTUBE_VIDEOS_DELETE_EXISTING` (default **off**) removes what earlier runs
  downloaded. Two flags on purpose: the first defaults to off, so deleting on it
  alone would erase already-archived video on every deployment that upgraded.
- **The thumbnail is not the video.** A `WebPage` carries a `.photo` (the card
  picture, tens of KB) or a `.document` (the file). Only the document side is
  gated. Its database twin is `media.mime_type IS NOT NULL`, non-NULL exactly for
  document-backed rows because `extract_media_attributes` reads mime_type off
  `.document`. `is_youtube_preview_video` and
  `DatabaseAdapter.get_webpage_preview_documents` must stay the same predicate.
- **Deleting the chat-folder entry frees nothing** when `DEDUPLICATE_MEDIA` is on:
  it is a symlink into `_shared/`, and one blob can sit behind many rows.
  `_cleanup_youtube_videos` reaps the blob too, but only after
  `count_shared_blob_references` (all accounts, by file name OR content hash,
  media and media_versions) reports none and no chat folder links to it. Rows
  from before content hashing carry no hash, so a hash-only count is not enough.
  Nothing else in this codebase reclaims a `_shared` blob — `_cleanup_existing_media`
  (SKIP_MEDIA_CHAT_IDS) still leaves them behind.
- **A link whose `_shared` entry is gone is broken, not trusted.**
  `broken_shared_link_target` (message_utils) is the one test. VERIFY_MEDIA, the
  download path and the transcription drain repair such a row through
  `media_integrity.repair_media_row`: a copy on disk is placed under the name the
  link holds (the link is never rewritten), otherwise the row goes back to
  `downloaded=0`. A `_shared` entry that exists but cannot be followed (git-annex,
  #143) stays trusted. Never move a published blob out of `_shared`.

### Logging Rules

- **By default, never log chat IDs, chat titles, topic IDs or topic titles.** Log only aggregated counts (e.g., "skipping N topics across M chats").
- **Naming a chat is the operator's choice.** With `LOG_CHAT_TITLES=true` (off by default), any log line where knowing the chat helps the operator may name it: the title through `chat_title_for_log(entity, config)` and, where useful, the id through `chat_id_for_log(chat_id, config)` (the marked id the archive stores, `-100…` for a channel; both in `telegram_archive/message_utils.py`). Always go through these gates, called inline by bare name, never unconditionally; with the flag off they return "" and the line is unchanged. Pass the chat entity, never a telethon `Dialog` (its title is the person's name in a private chat). `tests/test_no_account_pii_in_logs.py` exempts exactly these two names (and the id sink's first argument), and flags a chat object formatted whole (`{entity}`, its repr holds title and id) or a `get_peer_id(...)` anywhere else on a log line; do not rebind them, and do not widen `CHAT_ID_LOG_ALLOWLIST` instead.
- **Never log message content**, flag or no flag.

## CI/CD Pipeline

### Lint Workflow (`.github/workflows/lint.yml`)

CI runs **both** `ruff check .` AND `ruff format --check .`. Always run both locally before pushing:
```bash
python3 -m ruff check . && python3 -m ruff format --check .
```

### Test Workflow (`.github/workflows/tests.yml`)

- Runs `pytest tests/` with `--cov=telegram_archive --cov-report=xml`
- Uploads to Codecov
- Python 3.14 on Ubuntu
- Web tests (test_database_viewer, test_multi_user_auth, test_v720_features) require FastAPI/pydantic — may fail locally if versions mismatch

### CodeRabbit

- Free OSS plan has **hourly commit rate limits** (low threshold)
- The incremental review system marks rate-limited commits as "reviewed" even though no review was posted
- To force a full review after rate limit expires: comment `@coderabbitai full review`
- **Do NOT trigger repeatedly** — each trigger counts against the limit and extends the cooldown
- Wait the **full cooldown** (check the minutes shown in the rate limit message), then trigger exactly **once**

## Testing — Critical Patterns

### MagicMock Truthiness Pitfall

When using `MagicMock()` for Telegram message objects, any attribute access returns a truthy MagicMock. This breaks code that checks `message.reply_to` or `getattr(reply_to, "forum_topic", False)`.

**ALWAYS set these on mock messages:**
```python
msg = MagicMock()
msg.reply_to = None  # Prevents false-positive topic filtering
```

**ALWAYS set this on mock configs that use `MagicMock()` (not real Config):**
```python
config.should_skip_topic = MagicMock(return_value=False)
config.download_youtube_videos = False  # real default; a MagicMock reads truthy
```

`download_youtube_videos` matters because its real default is `False` and a bare
`MagicMock()` attribute is truthy, so a mock config silently gets the OPPOSITE of
what ships. A test that means "stock configuration" has to say so.

### Test Style

- Existing tests use `unittest.TestCase` with `MagicMock`/`AsyncMock` — follow this pattern for consistency
- Config tests use `patch.dict(os.environ, {...}, clear=True)` — required env vars: `TELEGRAM_API_ID`, `TELEGRAM_API_HASH`, `TELEGRAM_PHONE` (or a complete `TG_ACCOUNT_<N>_*` triple)
- Async tests need no decorator: `asyncio_mode = "auto"` in pyproject.toml
- The `TelegramBackup` is instantiated via `TelegramBackup.__new__(TelegramBackup)` with mocked `db`, `client`, `config`

### Frameworks

Use: pytest, pytest-asyncio, pytest-cov

### Coverage Target: 96%+ (non-web), 30-75% (web modules on CI)

- Web tests use `pytest.importorskip("fastapi")` — they skip locally when pydantic versions mismatch but run on CI (Python 3.14, Ubuntu)
- `asyncio_mode = "auto"` in pyproject.toml means `@pytest.mark.asyncio` decorators are NOT needed
- GitGuardian scans PRs — avoid realistic-looking passwords/secrets even in test data (use obvious fakes like `test@value/here`)
- Test files use `unittest.TestCase` classes with `setUp`/helper methods for mock wiring

### Version Files

Both `pyproject.toml` AND `telegram_archive/__init__.py` must be updated together when bumping versions — plus `uv.lock` and the image pins in `docker-compose.yml`, `README.md` and `scripts/migrate-sqlite-to-postgres.py` (`tests/test_release_pins.py` fails the release PR until every pin names the new version).

### Release Workflow

CI auto-creates GitHub releases from `v*.*.*` tags via `.github/workflows/release.yml`, and the same tag publishes the package to PyPI through trusted publishing and the `pypi` environment. That job refuses a tag that differs from the version files. Do NOT manually create releases — just tag and push:
```bash
git tag v7.6.0 && git push origin v7.6.0
```

## Alembic Migrations — Critical Reminders

- **The migrations ship in the package**: `telegram_archive/alembic.ini`, `telegram_archive/alembic/env.py` and `telegram_archive/alembic/versions/`. From a checkout, run `alembic -c telegram_archive/alembic.ini revision -m "..."` (or `upgrade head`). Code that needs the config calls `telegram_archive.db.migrations.alembic_config()`. `telegram-archive migrate` runs `upgrade head` for pip installs and fresh databases; it has no stamping ladder, which stays in `scripts/entrypoint.sh`.
- **`Base.metadata.create_all(checkfirst=True)`** creates ALL tables from SQLAlchemy models at once, including tables that should be created by future Alembic migrations. This means pre-Alembic databases can have schema objects from migrations that haven't "run" yet.
- **`scripts/entrypoint.sh`** stamps pre-Alembic databases by detecting which schema objects exist. **The stamping ladder is frozen at 018 on purpose** (both the PostgreSQL block and the SQLite block; the comment above the ladder explains why 019 to 022 added no rung, and 027 to 029 say the same in their headers). Do not add a rung for a new migration. A `create_all()` database is stamped at 018 and every later migration runs against a schema that may already have its objects, so the next bullet is what keeps it from crash-looping.
- **Every migration MUST be idempotent.** Use `sa.inspect(conn)` to check if tables/columns/indexes exist before creating them. The stamping logic only helps fresh databases (no `alembic_version` table); databases already stamped at an older version skip stamping entirely, so Alembic runs the migration against a schema that `create_all()` may have already populated. Pattern:
  ```python
  conn = op.get_bind()
  inspector = sa.inspect(conn)
  if "my_column" not in {c["name"] for c in inspector.get_columns("my_table")}:
      op.add_column(...)
  if "my_table" not in inspector.get_table_names():
      op.create_table(...)
  ```
- Check highest migration first, then descend (009 → 008 → 007 → ...).
- Test with both PostgreSQL and SQLite paths.

---

*Generated by [LynxPrompt](https://lynxprompt.geiser.cloud) CLI*


<!-- BEGIN BEADS INTEGRATION v:1 profile:minimal hash:6cd5cc61 -->
## Beads Issue Tracker

This project uses **bd (beads)** for issue tracking. Run `bd prime` to see full workflow context and commands.

### Quick Reference

```bash
bd ready              # Find available work
bd show <id>          # View issue details
bd update <id> --claim  # Claim work
bd close <id>         # Complete work
```

### Rules

- Use `bd` for ALL task tracking — do NOT use TodoWrite, TaskCreate, or markdown TODO lists
- Run `bd prime` for detailed command reference and session close protocol
- Use `bd remember` for persistent knowledge — do NOT use MEMORY.md files

**Architecture in one line:** issues live in a local Dolt DB; sync uses `refs/dolt/data` on your git remote; `.beads/issues.jsonl` is a passive export. See https://github.com/gastownhall/beads/blob/main/docs/SYNC_CONCEPTS.md for details and anti-patterns.

## Agent Context Profiles

The managed Beads block is task-tracking guidance, not permission to override repository, user, or orchestrator instructions.

- **Conservative (default)**: Use `bd` for task tracking. Do not run git commits, git pushes, or Dolt remote sync unless explicitly asked. At handoff, report changed files, validation, and suggested next commands.
- **Minimal**: Keep tool instruction files as pointers to `bd prime`; use the same conservative git policy unless active instructions say otherwise.
- **Team-maintainer**: Only when the repository explicitly opts in, agents may close beads, run quality gates, commit, and push as part of session close. A current "do not commit" or "do not push" instruction still wins.

## Session Completion

This protocol applies when ending a Beads implementation workflow. It is subordinate to explicit user, repository, and orchestrator instructions.

1. **File issues for remaining work** - Create beads for anything that needs follow-up
2. **Run quality gates** (if code changed) - Tests, linters, builds
3. **Update issue status** - Close finished work, update in-progress items
4. **Handle git/sync by active profile**:
   ```bash
   # Conservative/minimal/default: report status and proposed commands; wait for approval.
   git status

   # Team-maintainer opt-in only, unless current instructions forbid it:
   git pull --rebase
   git push
   git status
   ```
5. **Hand off** - Summarize changes, validation, issue status, and any blocked sync/commit/push step

**Critical rules:**
- Explicit user or orchestrator instructions override this Beads block.
- Do not commit or push without clear authority from the active profile or the current user request.
- If a required sync or push is blocked, stop and report the exact command and error.
<!-- END BEADS INTEGRATION -->

## Where the tracker syncs

This repo is public, so its tracker syncs only to the private remote named by `sync.remote` in `.beads/config.yaml`. The block above says sync uses "your git remote". Here that never means this GitHub repo. Don't add it as a Dolt remote and don't push `refs/dolt/*` to it.
