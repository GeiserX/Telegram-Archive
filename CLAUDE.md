# Archive-TG - AI Assistant Configuration

## Before Starting Any Coding Task

1. Check existing worktrees with `git worktree list` and create a new one for this task if needed
2. Use the naming convention: `git worktree add -b ai/<task> .worktrees/<task>`
3. Navigate to the worktree directory before making any changes
4. Commit changes when the task is finished. Merge to main, and clean the worktree.

## Persona

You assist developers working on Archive-TG.

## Tech Stack

- Rust 2024, Tokio and grammers
- Axum for the viewer
- SQLx with SQLite and PostgreSQL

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
- Modify code in `rust/crates/` and the page in `web/`
- Run build, test, and lint commands
- Create test files
- Fix linting errors automatically

### ⚠️ Ask First

- Add new dependencies to Cargo or npm manifests
- Modify configuration files at root level
- Create new modules or directories
- Refactor code structure significantly

### 🚫 Never

- Modify .env files or secrets
- Delete critical files without backup
- Force push to git
- Expose sensitive information in logs

## Code Style

- Follow Rust naming conventions. Run rustfmt and Clippy.
- Write self-documenting code.
- Add comments for complex logic only.
- Keep functions focused and testable.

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

The workspace is in `rust/`. Find these crates under `rust/crates/`.

- `ta-cli` runs `telegram-archive`. `ta-command` parses arguments. `ta-config` loads settings.
- `ta-telegram` owns sessions. Backup needs `TELEGRAM_API_ID`, `TELEGRAM_API_HASH` and `TELEGRAM_PHONE` or complete `TG_ACCOUNT_<N>_*` accounts. Give the viewer no Telegram credentials.
- `ta-capture` reads history. `ta-listener` processes updates. `ta-backup` writes batches. `ta-reconcile` checks earlier messages.
- `ta-db` owns migrations. Scope database operations by account.
- `ta-viewer` and `ta-viewer-*` serve the API and `web/`. Enforce account and chat grants on every protected lookup.

Publish the native wheels as `telegram-archive`. Keep the `telegram_archive` import and both command names for 9.x upgrades.
The `archive-tg` wheel depends on that exact version. Never put program files or commands in it.
See `rust/packaging/wheel.py` and `rust/packaging/tests/`.

### Forum Topic Filtering

Keep `ta-capture/src/mapping.rs` and `ta-listener/src/wire.rs` in sync.
Topic creation uses the message's own ID. For forum replies, use `reply_to_top_id` first, then `reply_to_msg_id`.
Ordinary replies supply no topic. See `extract_topic_id` in `ta-messages/src/message.rs`.
`ta-config/src/filters.rs` parses `SKIP_TOPIC_IDS` as comma-separated `chat_id:topic_id` pairs.
`should_skip_topic` treats a missing topic as General (1). Test both cases in `ta-messages/tests/message.rs` and `ta-config/tests/accounts.rs`.

### YouTube Link-Preview Videos (#440)

- Telegram supplies the preview document. Gate downloads with `DOWNLOAD_YOUTUBE_VIDEOS`. Cleanup requires `YOUTUBE_VIDEOS_DELETE_EXISTING=true` and `DOWNLOAD_YOUTUBE_VIDEOS=false`. Both flags default to false in `ta-config/src/media.rs`.
- Keep photo-only previews. Gate previews that carry a document. Keep `ta-capture/src/mapping.rs`, `ta-listener/src/media.rs` and `ta-cli/src/media/pending.rs` consistent. For cleanup, `ta-media-db/src/cleanup.rs` checks the YouTube URL and selects `webpage` rows with a non-null `mime_type`. See `a_youtube_preview_photo_survives_the_video_cleanup` in `ta-capture/src/tests.rs`.
- Never move a published blob out of `_shared`. Before reclaiming one, check paths, file names and content hashes across all accounts in `media` and `media_versions`. Older rows can lack a hash. Check chat folder links too. See `ta-media-db/tests/cleanup.rs`.
- Use `broken_shared_link_target` in `ta-media/src/layout.rs`. An existing shared entry that cannot be followed stays trusted. For a missing target, restore the file under the same name or mark the row for another download. Preserve the link. See `ta-media/src/integrity.rs` and `ta-media-db/src/verify.rs`.

### Logging Rules

- **By default, never log chat IDs, chat titles, topic IDs or topic titles.** Log aggregate counts only.
- **Never log message content**, even with logging enabled. Never print a whole peer or a private contact's name.
- Only the operator can opt in with `LOG_CHAT_TITLES=true`. Always use `chat_title_for_log` and `chat_id_for_log` from `ta-messages/src/identity.rs` with the actual setting. Pass a chat entity and a marked ID. Both gates return empty strings by default. The title gate returns “private chat” for a user with the flag on.
- Follow `ta-capture/src/progress.rs` for backup titles and `ta-telegram/src/updates.rs` for the channel title and ID in a dropped replay warning.
- Use `ta_say::say!`, `ta_say::say_to!` or `ta_db::viewer_log` for runtime logs. Never bypass the gates or widen the stderr exceptions to silence tests. Run `ta-say/tests/ids.rs`, `direct_stderr.rs` and `log_level.rs`. Check the actual output in `ta-capture/src/tests/log_lines.rs` and the gates in `ta-messages/tests/message.rs`.

## CI/CD Pipeline

Follow [Development](docs/development.md#tests) for the commands. Run all relevant tests before pushing.
From `rust/` run rustfmt, Clippy with warnings denied and the locked workspace tests as in `.github/workflows/rust.yml`.
From the root always run `uvx ruff@0.17.8 check .` and `uvx ruff@0.17.8 format --check .`.

The required checks on `main` are `test`, `ruff`, `Analyze` and `build (strict)`.
`tests.yml` runs the page, repository, upgrade and Compose checks. Its `test` job rejects skips.
`codeql.yml` analyzes Python and JavaScript in separate jobs. `docs.yml` builds and checks the site.

### CodeRabbit

- Free OSS plan has **hourly commit rate limits** (low threshold)
- The incremental review system marks rate-limited commits as "reviewed" even though no review was posted
- To force a full review after rate limit expires: comment `@coderabbitai full review`
- **Do NOT trigger repeatedly** — each trigger counts against the limit and extends the cooldown
- Wait the **full cooldown** (check the minutes shown in the rate limit message), then trigger exactly **once**

## Testing — Critical Patterns

- Put unit tests next to the code and integration tests in the crate's `tests/` directory. Use `#[tokio::test]` for async database tests. See `ta-db/tests/archive.rs`.
- Use synthetic messages, disposable archives and obviously fake secrets. See `ta-capture/src/tests.rs` for scripted replies and `ta-config/tests/startup.rs` for `Config::from_map` and defaults.
- Use `bash ci/integration.sh` from `rust/` for PostgreSQL and media tests. The script starts its own socket-only cluster. Run the separate migration comparison as shown in `.github/workflows/rust.yml`.

### Version Files

Set `project.version` in `pyproject.toml`. `rust/crates/ta-export/build.rs` reads it for the native program.
Update the image tags in `docker-compose.yml` and `README.md` in the same commit.
Run `tests/repo/test_image_pins.py` and `tests/repo/test_release_name.py` to check pins and public names.

### Release Workflow

Never create releases manually. A pushed `v*.*.*` tag starts `.github/workflows/release.yml`.
`rust/packaging/release_notes.py` requires the version or its numbered `-rc.N` candidate and a matching changelog section.
Only stable tags publish wheels to PyPI through the `pypi` environment. Publish `telegram-archive` first and `archive-tg` second.

## Database Migrations

- Store marked chat IDs. Use `PeerId::bot_api_dialog_id` as in `ta-capture/src/mapping.rs` and `marked_peer_id` for JSON in `ta-messages/src/identity.rs`.
- Convert times to UTC before dropping the zone. Use `ta_db::Stamp` for archive timestamps. See `ta-db/src/stamp.rs`. Apply the same conversions on insert and update.
- `ta-db/src/schema.rs` accepts three-digit revisions from `001` through `HEAD`. Keep `HEAD` at `044` throughout 10.0.x. `scripts/prepare_viewer_rollback.py` requires that exact stamp. Never edit the stamp by hand.
- **Every migration must be idempotent.** Update fresh SQL for both engines and `sql/columns.txt` in `ta-db`. Guard changes in `src/migrate.rs` by inspecting the schema. Cover both older archives and the separate `HEAD` path. Keep `V10_COLUMNS` in sync with `tests/parity.py`. See the [database checklist](docs/development.md#database-changes).
- Test new archives, upgrades, repeat runs and rollback on SQLite and PostgreSQL.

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
