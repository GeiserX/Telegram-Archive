# Telegram Archive v10.0.0: configuration and breaking changes

v10.0.0 is the release that switches the backup and the viewer from Python to Rust. A major release is the one moment when we can fix things that need a breaking change. This page says which ones we fix, how each existing install moves across without manual work, and what we leave alone.

The [decisions](#decisions) define the 10.0 release. The [implementation plan](PLAN.md) tracks the remaining work and checks.

## Recommendation

**Keep environment variables as the only home for settings. Do not add a configuration file, and do not store deployment settings in the database.** Fix how the variables are wired, named, parsed and checked instead.

The pain users report comes from how today's variables are delivered, not from the format:

- The stock compose file restates about 60 defaults, and one of them broke every default login from 7.5.0 to 7.15.0 (#193).
- The viewer receives only an allowlist, so settings put in `.env` silently do nothing there.
- One database has five names, and the code that picks between them disagrees with the line that logs it.
- Three booleans read `1` as false.

A file would fix none of these. It would also hurt the users with the least room to adapt: Unraid templates are forms of environment variables. Every comparable project that has a file also grew an environment override layer, which leaves two sources of truth (Gitea, Grafana). Projects with an editable second source collect "I changed compose and nothing happened" reports (Vaultwarden, Immich, Paperless-ngx).

What changes in v10:

1. **The compose file stops restating settings.** The backup reads both environment files. Compose passes only registry-approved names from the project environment to the viewer. Telegram credentials go in `telegram.env`, which only the backup reads. The viewer mounts only `./data/backups`, so it never sees the Telegram session files.
2. **9.x settings keep working.** v10 translates every 9.x name in memory on every start, prints one grouped report of what it translated, and writes nothing. Old names are removed in v11.
3. **The image accepts the 9.x command lines.** `python -m telegram_archive schedule`, `uvicorn …` and the other forms in every existing compose file map to the new binary. Without this, every stock install crash-loops on upgrade.
4. **One parser per type, and every problem at once.** Each error names the variable, says what is wrong and says what to write. Whatever started on 9.x still starts, with a warning. The one exception is a security switch whose meaning would silently flip.
5. **Any secret or chat id list can come from a file**, through `NAME_FILE`.
6. **Three new commands change nothing on disk.** `config check` validates, `config show` prints the settings with secrets redacted, and `config migrate` prints a cleaned `.env` to paste.
7. **One table of settings in `ta-config`** drives validation, redaction, `config show`, the reference page and a test that every name the code reads is in the table.

Outside configuration, these are the biggest wins, in order:

1. Keep Unraid on 9.x until users choose v10.
2. Keep schema revision 044 so the 9.14.2 images can reopen the archive with the original 9.x configuration.
3. Accept the 9.x command lines.
4. Use one `auth` command for every first login.
5. Import existing Telegram logins, so nobody signs in again.

The [ranked list](#breaking-change-candidates) has 17 items.

## Configuration inventory

We read every configuration input on `main` (9.14.2): every environment read in `telegram_archive/`, the scripts, both Dockerfiles, `docker-compose.yml`, the docs and the Rust `ta-config` crate. The full per-name table is in the [appendix](#appendix-every-configuration-input).

### Counts

| What | Count |
|---|---:|
| Distinct names and patterns | 204 |
| Fixed names read by the code | 178 (171 by the Python package and scripts, 7 by the images, the release script or Rust only) |
| Per-account `TG_ACCOUNT_<N>_*` patterns | 21 (5 for credentials, session and label, and 16 filter overrides) |
| Names that exist only in the docs or the runtime | 5 (`TZ`, plus 4 documented as ignored) |
| Read by the backup (alone or with the viewer) | 149 |
| Read by the viewer (alone or with the backup) | 56 |
| Already parsed by the Rust `ta-config` crate | 116 of the 171 Python names, plus all 21 patterns |
| Defaults restated in the stock compose file | about 60, across two `environment:` blocks |
| Lines in `.env.example` | 622 |
| Closed issues that show configuration pain | 50 of 131 |

### Problems

| Problem | Rows | Examples and evidence |
|---|---:|---|
| One setting, two or more names | 10 | `INCLUDE_CHAT_IDS`/`GLOBAL_INCLUDE_CHAT_IDS` and two more alias pairs. Also `DATABASE_PATH`, `DATABASE_DIR` and `DB_PATH` for one SQLite file. The connection code checks `DATABASE_PATH`, then `DATABASE_DIR`, then `DB_PATH` (`telegram_archive/db/base.py:89-97`), but the line that logs the path checks them in another order (`:287-298`), so the log can name a different file than the one opened (#144) |
| Legacy aliases | 3 | `INCLUDE_CHAT_IDS`, `EXCLUDE_CHAT_IDS`, `INCLUDE_FOLDER_IDS` |
| Inconsistent naming | 17 | `TELEGRAM_PHONE` against `TG_ACCOUNT_<N>_PHONE_NUMBER`, `DB_*` against `DATABASE_*`, `MAX_MEDIA_SIZE_MB` against `MEDIA_MAX_*` |
| Inconsistent parsing | 3 + 1 | `ALLOW_ANONYMOUS_VIEWER`, `TRUST_PROXY_HEADERS` and `DB_ECHO` read only the word `true`, so `1` means false (`telegram_archive/web/main.py:837-838`). `SECURE_COOKIES` has a third, automatic state |
| Defaults that disagree | 2 | `VIEWER_PORT` is 8080 in code (`telegram_archive/realtime.py:246`) and 8000 in the images. `VIEWER_TIMEZONE` defaults to `Europe/Madrid` (`telegram_archive/config.py:1261`) |
| Secrets | 15 | Telegram API hashes, proxy credentials, `POSTGRES_PASSWORD`, `DATABASE_URL`, `VIEWER_PASSWORD`, `OIDC_CLIENT_SECRET`, `VAPID_PRIVATE_KEY`, transcription and webhook secrets. None can be read from a file |
| Lists or JSON packed into one string | 50 | Every chat and folder id list, `TRANSCRIPTION_TYPES`, `EVENT_WEBHOOK_HEADERS` (JSON). A new line inside a list is an error (#32) |
| Per-chat or per-account settings in env | 43 | 16 filter overrides times N accounts, plus the global lists. A second account inherited the first account's whitelist (#313) |
| Settings that interact with others | 146 | `CHAT_IDS` disables every other filter (#33, [#48](https://github.com/GeiserX/Telegram-Archive/issues/48)). Proxy fields must come as a set. `TRANSCRIPTION_ENABLED` gates 18 others. `EXCLUDE_DELETE_EXISTING` deletes archived chats |
| Undocumented | 6 | All are Python runtime names (`PYTHONPATH` and similar) that the Rust images drop |
| Documented but read by nothing | 4 | `LISTEN_ALBUMS`, `AVATAR_REFRESH_HOURS`, and two names the docs list as "ignored". `MASS_OPERATION_BUFFER_DELAY` is still parsed and validated, and then never used |
| Delivery gaps in compose | n/a | The viewer receives only an allowlist, so viewer settings in `.env` silently do nothing (`docker-compose.yml:240-248`). A restated default broke every default login from 7.5.0 to 7.15.0 (#193), and another replaced an intentionally empty `CHAT_TYPES` (#48). The viewer mounts all of `./data`, including the Telegram session files, which grant more access than the API hash the allowlist keeps out |

### What users reported

The 50 issues cluster on four themes:

- **The viewer opens a different database, or none** (#10, [#44](https://github.com/GeiserX/Telegram-Archive/issues/44), [#141](https://github.com/GeiserX/Telegram-Archive/issues/141), [#144](https://github.com/GeiserX/Telegram-Archive/issues/144)). This is the most reported failure.
- **A setting does not do what its name says** (#24, [#26](https://github.com/GeiserX/Telegram-Archive/issues/26), [#46](https://github.com/GeiserX/Telegram-Archive/issues/46), [#193](https://github.com/GeiserX/Telegram-Archive/issues/193), [#234](https://github.com/GeiserX/Telegram-Archive/issues/234), [#313](https://github.com/GeiserX/Telegram-Archive/issues/313), [#444](https://github.com/GeiserX/Telegram-Archive/issues/444)).
- **Lists and filters are hard to write and to reason about** (#5, [#32](https://github.com/GeiserX/Telegram-Archive/issues/32), [#33](https://github.com/GeiserX/Telegram-Archive/issues/33), [#48](https://github.com/GeiserX/Telegram-Archive/issues/48), [#117](https://github.com/GeiserX/Telegram-Archive/issues/117), [#125](https://github.com/GeiserX/Telegram-Archive/issues/125)).
- **First setup: permissions, login and the container command** (#54, [#55](https://github.com/GeiserX/Telegram-Archive/issues/55), [#145](https://github.com/GeiserX/Telegram-Archive/issues/145), [#584](https://github.com/GeiserX/Telegram-Archive/issues/584), [#590](https://github.com/GeiserX/Telegram-Archive/issues/590)). On Unraid, a container started without a command printed help and exited (#584). The startup summary went out before logging was set up, so nobody saw its warnings (#445).

None of these needs a configuration file to fix. Each needs better delivery, parsing or messages, which the next section covers.

## Proposed configuration

### Sources and load order

Low to high:

1. Built-in defaults.
2. Native installs use an explicit `--env-file PATH` or `./.env`. Process values still win. In 10.x, also look for the 9.x checkout root above the executable and working directory, identified by `telegram_archive/config.py` and `pyproject.toml`. If its `.env` differs from the selected file, name the skipped path in the startup report and in `config check`. When neither file is found, warn native users to specify the old checkout's absolute path. A binary installed elsewhere cannot discover an unrelated checkout. An explicit path disables discovery. Containers skip discovery entirely.
3. The process environment. In Docker this is everything compose delivers through `env_file:` and `environment:`.
4. `NAME_FILE` for a setting that allows it. The value is the file's content.
5. Command-line flags of the command that runs.

v10 never writes to the environment, never writes a translated config to disk, and never edits a user's `.env` or compose file.

### Names

A name changes only when two names mean the same thing. Everything else keeps its 9.x name, even where it looks odd, because every rename costs every blog post, Unraid template and forum answer.

| 9.x name | v10 name | How a conflict resolves |
|---|---|---|
| `INCLUDE_CHAT_IDS` | `GLOBAL_INCLUDE_CHAT_IDS` | The new name wins when it is not empty, as in 9.x |
| `EXCLUDE_CHAT_IDS` | `GLOBAL_EXCLUDE_CHAT_IDS` | The new name wins when it is not empty, as in 9.x |
| `INCLUDE_FOLDER_IDS` | `GLOBAL_INCLUDE_FOLDER_IDS` | The new name wins when it is not empty, as in 9.x |
| `DATABASE_PATH` | `DB_PATH` | The old name wins, as in 9.x. The report prints the `DB_PATH=` line to write |
| `DATABASE_DIR` | `DB_PATH` (`<dir>/telegram_backup.db`) | The old name wins, as in 9.x. The stock 9.x compose always sets `DB_PATH`, so a user who added `DATABASE_DIR` has both, and v10 must open the same file 9.x opened |

Each target name is one that 9.14.2 already reads. A user who applies the renames can still roll back to 9.14.2.

**Reported and ignored:** `LISTEN_ALBUMS` and `AVATAR_REFRESH_HOURS` (9.x already ignores them), `MASS_OPERATION_BUFFER_DELAY` (unused), `ALEMBIC_CONFIG` and `PYTHON_DOTENV_DISABLED` (Python only). A bad value in one of these no longer stops startup.

**Script-only names become flags:** `TELEGRAM_PHONE_CODE_HASH`, `SESSION_PATH`, `SQLITE_PATH` and `MEDIA_PATH` move to flags of the subcommands that replace those scripts. Through 10.x the subcommands still read the variable when the flag is absent.

**Kept as they are:** `TELEGRAM_PHONE` next to `TG_ACCOUNT_<N>_PHONE_NUMBER`, the per-account `INCLUDE_CHAT_IDS` suffix without `GLOBAL_`, `DATABASE_TIMEOUT` next to `DB_*`, and `POSTGRES_*`, which the optional postgres service shares. The docs explain each in one line.

**Not in v10.0:** no global `TA_` prefix, no account renumbering, and no inheritance of API id and hash from `TELEGRAM_*` into extra accounts. The last one saves two lines per account but adds a setup that 9.x rejects, which would block a rollback.

### Parsing

| Rule | Why it is safe for a config that works today |
|---|---|
| One boolean parser everywhere: `1/true/yes/on` and `0/false/no/off`, any case | 9.x reads `1` as false for `ALLOW_ANONYMOUS_VIEWER`, `TRUST_PROXY_HEADERS` and `DB_ECHO`. For those three, a value that 9.x read as false and v10 would read as true stops startup: "ALLOW_ANONYMOUS_VIEWER=1: 9.x read this as false. Write true or false." Silently opening the viewer on upgrade would be a security bug. This is the one deliberate new stop |
| `SECURE_COOKIES` keeps three states | Only `true` and `false` force a value. Anything else means "detect from the request". A generic boolean would turn `0` into "off" where 9.x detected automatically |
| Lists split on commas and new lines | In 9.x a new line inside a list was an error, so no working config changes meaning. Fixes [#32](https://github.com/GeiserX/Telegram-Archive/issues/32) |
| `CHAT_TYPES=` keeps its 9.x meaning (no types), with a warning that names `none` | The rewrite plan requires parity for missing and empty values. An empty selection must stay empty after an upgrade |
| Silent fallbacks (`LOG_LEVEL`, `PUSH_NOTIFICATIONS`, `PARALLEL_DOWNLOAD_PART_SIZE_KB`, `DATABASE_TIMEOUT`) still fall back, now with a warning | It still starts. The user learns about the problem |
| The viewer crash cases (`AUTH_SESSION_DAYS`, `MAX_WS_*`) and the generic `invalid literal for int()` errors become messages that name the variable and the entry | They stopped startup before. Now the message says what to fix |
| The viewer checks only the settings it reads | A viewer no longer refuses to start over a `DELETION_MODE` it never uses |
| `TG_ACCOUNT_<N>_*` keeps its strict name check | It already catches typos |

### Secrets and lists from files

`NAME_FILE=/absolute/path` works for every setting the table marks as secret, and for every chat id list:

- Telegram credentials, single and per account, and the proxy credentials.
- `DATABASE_URL`, `POSTGRES_PASSWORD`, `VIEWER_PASSWORD`, `OIDC_CLIENT_SECRET`, `INTERNAL_PUSH_SECRET`, `VAPID_PRIVATE_KEY`.
- `TRANSCRIPTION_API_KEY`, `TRANSCRIPTION_WEBHOOK_SECRET`, and the event webhook URL and headers.
- Every chat and folder id list, single and per account. In a list file, ids are separated by commas or new lines.

Rules:

- Setting both `NAME` and `NAME_FILE` to non-empty values stops startup. Compose often injects an empty `NAME`, so an empty value next to a file is allowed.
- The file is read once, as UTF-8, up to 1 MiB. One trailing new line is removed. A directory, an unreadable file or invalid text stops startup.
- An empty list file stops startup, so a truncated allowlist can never widen what gets archived.
- A failed read never falls back to a default.
- The error names the variable and the path, never the content: "TELEGRAM_API_HASH_FILE: cannot read /run/secrets/tg_hash: permission denied. The container runs as uid 1000. Make the file readable by that user."
- Each process reads only the files of settings it uses. The backup never opens the viewer's password file.
- `HEARTBEAT_FILE` stays its own setting, because `HEARTBEAT` is not one.

### Validation

Validation runs in two passes, collects every problem, then stops once with the whole list:

1. Each variable: type, range, allowed values, URL shape, chat id syntax.
2. Across variables: proxy completeness, OIDC all-or-nothing, webhook needs the listener, contiguous account numbers, duplicate phones and session names. New warnings:
   - `CHAT_IDS` set with other filters: list the filters it disables (#33, [#48](https://github.com/GeiserX/Telegram-Archive/issues/48)).
   - `DATABASE_URL` and `DB_TYPE` disagree: say which one wins.
   - `POSTGRES_PASSWORD` set while SQLite is in use.
   - `VIEWER_USERNAME` without `VIEWER_PASSWORD`.
   - Telegram secrets reached the viewer: "TELEGRAM_API_HASH reached the viewer, which does not need it. Remove it from the viewer's env file."
   - The viewer can see a session folder (checked from file metadata only).
   - An unknown name close to a known one, within our own prefixes: "LISTEN_DELETION is not a setting. Did you mean LISTEN_DELETIONS?"
   - A value that keeps an inline comment, which happens with `docker run --env-file`: "MAX_MEDIA_SIZE_MB = "100   # MB": move the comment to its own line."

```text
error: configuration has 2 problems; nothing was started

  GROUPS_INCLUDE_CHAT_IDS: entry 3 "abc" is not a chat id
    write integers such as -1001234567890, separated by commas or new lines

  TELEGRAM_API_HASH_FILE: cannot read /run/secrets/telegram_api_hash (permission denied)
    the container runs as uid 1000; make the file readable by that user

Fix .env, run `telegram-archive config check`, then `docker compose up -d`.
```

Secret values never appear in a message. Phone numbers are masked (`+34•••••994`).

**Same database check.** A viewer can open a different database and display an empty archive ([#144](https://github.com/GeiserX/Telegram-Archive/issues/144)). The backup publishes its database identity independently in `BACKUP_PATH/.telegram-archive-database.json`, on the archive mount both containers share. After checking the schema it atomically replaces that file with the database kind and schema revision. For SQLite, include the absolute path and, where available, the filesystem device and inode. For PostgreSQL, include the host, port and database name. Never write a URL, user, password or connection options. A failed publication warns and leaves capture running.

The viewer reads that file at startup and compares it with the database it opened. A mismatch names the settings and mount to check. Separate mounts can expose different files under the same SQLite path. Compare the device and inode too. If either side lacks file identity and the paths match, report that the location is unverified. If the file is missing, unreadable or malformed, report that the backup location could not be verified. A missing marker does not establish that the viewer opened the wrong archive. The last successful publication can be stale after a move. Restart the backup first and compare again. The marker is advisory and never selects an archive.

`config check` compares the marker with the configured target and expected revision 044 offline. It can read filesystem metadata for an existing SQLite file. It never opens a database. Test identical paths backed by different files, two different databases under one archive mount, a copied archive, a missing marker and a read-only directory. No configuration command may create or replace the marker.

### Commands

```sh
docker compose run --rm --no-deps telegram-backup config check [--strict] [--for 9]
docker compose run --rm --no-deps telegram-viewer config check
docker compose run --rm --no-deps telegram-backup config show [--all] [--json]
docker compose run --rm --no-deps telegram-backup config migrate
telegram-archive config docs
```

- **`config check`** validates the settings of that container's role and prints the report. Exit 0 means valid, warnings included. 1 means errors. 2 means a command-line mistake. `--strict` turns warnings into errors. `--for 9` lists the v10-only settings that would stop a rollback to 9.14.2, such as a `_FILE` setting.
- **`config show`** prints the effective settings and where each came from. It shows values that differ from the default, and `--all` shows every setting. Secrets show `<set>` and their source. Lists show a count. With invalid input it prints the errors and withholds the settings.
- **`config migrate`** prints two templates on standard output. It applies renames, omits ignored and default settings, and groups the rest by purpose. It prints only commented placeholders for inline secrets and file inputs. In a private editor, move each original secret line to the indicated file, or put its value in a protected file and supply the matching `NAME_FILE` path. Keep paths to mounted files valid inside the relevant container. The command never prints secret values or writes files.
- **`config docs`** prints the reference page from the table, so `docs/reference/environment-variables.md` is generated and cannot drift.

None of these creates a directory, connects to a database, opens a session, contacts Telegram or creates a secret. Two defects in the current Rust branches break this rule, and we fix them first:

- `ta-config`'s `from_env` creates directories before all checks have run (`rust/crates/ta-config/src/lib.rs:172-188`).
- The pending CLI returns success for an invalid configuration ([PR #693](https://github.com/GeiserX/Telegram-Archive/pull/693), `rust/crates/ta-command/src/lib.rs:230-240`).

```text
SETTING              VALUE                                SOURCE
DB_PATH              /data/backups/telegram_backup.db     DATABASE_DIR (renamed, see report)
SCHEDULE             0 3 * * *                            derived (listener on)
accounts             1: phone +34•••••994, api hash <set>  telegram.env
VIEWER_PASSWORD      <set>                                file /run/secrets/viewer_password
GROUPS_INCLUDE_CHAT_IDS  3 ids                            .env
```

### The startup report

Each start prints one report after logging is set up. In 9.x a startup summary once went out before logging was ready, so nobody saw it (#445). The report groups the about 40 defaults that the stock 9.x compose injects, so they do not bury the useful lines:

```text
config: 9.x settings found. Everything below still works in 10.x; old names stop working in 11.0.
  warning   Skipped /old/checkout/.env. Use --env-file /old/checkout/.env to select it.
  renamed   INCLUDE_CHAT_IDS -> GLOBAL_INCLUDE_CHAT_IDS (value kept)
  renamed   DATABASE_DIR=/data/db -> write DB_PATH=/data/db/telegram_backup.db
            (DB_PATH=/data/backups/telegram_backup.db is ignored while DATABASE_DIR is set, as in 9.x)
  ignored   AVATAR_REFRESH_HOURS (unused since 9.x; delete the line)
  derived   SCHEDULE=0 3 * * * (listener on)
  default   17 settings hold their default value (config show --all)
  `telegram-archive config migrate` prints a cleaned .env to paste.
```

A name set to a value other than its default is always listed by name.

**Users of 9.0 and 9.1.** In 9.2 the listener, immediate media and reactions changed from off to on, and the default schedule changed with the listener (`v9.1.0:telegram_archive/config.py:691,989,1013,1024` against `v9.2.0:…:986,995,1019,1031`). An install that never set these cannot tell v10 which version it ran before. v10 uses the 9.14.2 defaults and marks them `derived` in the report. The release notes give these four lines for anyone coming straight from 9.0 or 9.1 who wants the old behaviour:

```dotenv
ENABLE_LISTENER=false
SCHEDULE=0 */6 * * *
LISTEN_NEW_MESSAGES_MEDIA=false
LISTEN_REACTIONS=false
```

**A preview in 9.x.** The last 9.x minor includes `config migrate` and `config check --for 10`. Compare its migration report with the Rust command on the same settings before publishing that minor. Both commands run on request and leave the archive untouched.

### Rust implementation

Keep `ta-config`. It already has typed groups, a `Debug` that hides secrets, a `from_map` for tests, and the hard parts of account and filter resolution (`rust/crates/ta-config/src/accounts.rs`, `filters.rs`). Add:

| Module | Holds |
|---|---|
| `spec.rs` | One static table, one row per setting: name, role, secret, file allowed, default, help text. It drives validation, redaction, `config show`, `config docs` and typo hints |
| `legacy.rs` | One static table of 9.x names: renamed, ignored, script-only |
| `source.rs` | Process environment snapshot, native `.env`, `_FILE` resolution |
| `report.rs` | Problems, legacy uses, the text and JSON printers |

```rust
pub enum Role { Backup, Viewer, Auth, Maintenance }
pub enum Origin { Default, Derived, DotEnv, Env, File(PathBuf), Legacy(&'static str), Flag }

pub struct Spec {
    pub name: &'static str,
    pub roles: &'static [Role],
    pub secret: bool,
    pub file_allowed: bool,
    pub default: Option<&'static str>,
    pub help: &'static str,
}
pub static SETTINGS: &[Spec] = &[/* one row per setting */];

pub struct Secret(String);          // Debug and Display print "<set>"; no Serialize

pub struct Loaded<T> {
    pub settings: T,                // BackupConfig or ViewerConfig
    pub origins: BTreeMap<&'static str, Origin>,
    pub report: Report,             // problems, warnings, legacy uses
}

pub fn load(role: Role, opts: &LoadOptions) -> Result<Loaded<RoleConfig>, Report>;
```

Dependencies: the existing `thiserror`, `serde`, `serde_json` and `chrono-tz`, the cron parser in `ta-schedule`, plus `url` and `strsim`. No `figment`, `config-rs` or `envy`: their layering exists to merge files we do not have, and serde-based environment loading names struct paths in errors instead of variable names.

Tests:

- Every name the code reads appears in `SETTINGS`, and every row is read somewhere.
- The 9.x translation matches the Python resolver on a matrix of 9.0, 9.1 and 9.14.2 compose files, with absent, empty, whitespace, `none` and conflicting values.
- A distinctive value planted in every secret never appears in standard output, standard error, JSON, `Debug`, errors or a failed start.
- `config check` and `config show` on read-only empty storage with the network off change nothing.

### Compose before and after

#### One account, SQLite, today (9.14.2, abridged)

The stock file is 432 lines. Users copy a 622-line `.env.example` and fill these lines:

```dotenv
TELEGRAM_API_ID=12345678
TELEGRAM_API_HASH=<your-api-hash>
TELEGRAM_PHONE=+15551234567
VIEWER_USERNAME=admin
VIEWER_PASSWORD=choose-a-long-password
VIEWER_TIMEZONE=Europe/London
```

```yaml
services:
  telegram-backup:
    image: drumsergio/telegram-archive:9.14.2
    command: ["python", "-m", "telegram_archive", "schedule"]
    env_file: [{ path: .env, required: false }]
    environment:
      BACKUP_PATH: /data/backups
      DB_TYPE: ${DB_TYPE:-sqlite}
      DB_PATH: ${DB_PATH:-/data/backups/telegram_backup.db}
      VIEWER_HOST: ${VIEWER_HOST:-telegram-viewer}
      VIEWER_PORT: ${VIEWER_PORT:-8000}
      CHAT_TYPES: ${CHAT_TYPES:-private,groups,channels}
      # ... about 40 more restated defaults
    volumes: ["./data:/data"]

  telegram-viewer:
    image: drumsergio/telegram-archive-viewer:9.14.2
    ports: ["127.0.0.1:8000:8000"]
    environment:                     # allowlist: anything not listed is ignored
      VIEWER_USERNAME: ${VIEWER_USERNAME:-}
      VIEWER_PASSWORD: ${VIEWER_PASSWORD:-}
      VIEWER_TIMEZONE: ${VIEWER_TIMEZONE:-Europe/Madrid}
      DB_TYPE: ${DB_TYPE:-sqlite}
      DB_PATH: ${DB_PATH:-/data/backups/telegram_backup.db}
      # ... about 30 more
    volumes: ["./data:/data"]        # includes data/session
```

#### One account, SQLite, v10

`telegram.env`, read only by the backup:

```dotenv
TELEGRAM_API_ID=12345678
TELEGRAM_API_HASH=<your-api-hash>
TELEGRAM_PHONE=+15551234567
```

`.env`, read by both:

```dotenv
VIEWER_USERNAME=admin
VIEWER_PASSWORD=choose-a-long-password
VIEWER_TIMEZONE=Europe/London
# Only shared and viewer settings belong here. Put backup secrets in telegram.env.
```

```yaml
x-hardening: &hardening
  restart: unless-stopped
  read_only: true
  tmpfs: [/tmp]
  cap_drop: [ALL]
  security_opt: [no-new-privileges:true]

services:
  telegram-backup:
    <<: *hardening
    image: drumsergio/telegram-archive:10.0.0
    stop_grace_period: 90s
    env_file:
      - { path: .env, required: false }
      - { path: telegram.env, required: false }
    environment:
      VIEWER_HOST: ${VIEWER_HOST:-telegram-viewer}
      VIEWER_PORT: ${VIEWER_PORT:-8000}
    volumes: ["./data:/data"]

  telegram-viewer:
    <<: *hardening
    image: drumsergio/telegram-archive-viewer:10.0.0
    ports: ["127.0.0.1:8000:8000"]
    environment:  # generated viewer allowlist, abridged
      VIEWER_HOST: 0.0.0.0
      VIEWER_PORT: "8000"
      VIEWER_USERNAME:
      VIEWER_PASSWORD:
      VIEWER_TIMEZONE:
    volumes: ["./data/backups:/data/backups"]   # the archive only, never the sessions
```

Each image supplies its own command. The two address pairs describe the Compose network. The backup sends SQLite updates to `telegram-viewer:8000`. The viewer listens on `0.0.0.0:8000`. The generated viewer list includes shared settings, viewer settings and their supported file inputs. Empty YAML entries pass through only supplied project values. CI compares this list with the registry, renders the two services with synthetic settings and checks their delivered environments.

On first run, create `data/backups` and `data/session` for UID 1000, run `docker compose run --rm telegram-backup auth`, then `docker compose up -d`.

#### Two accounts, PostgreSQL, secrets in files, today (9.14.2)

```dotenv
# .env: copy TELEGRAM_* into TG_ACCOUNT_1_*, but keep the old lines too,
# or compose warns they are unset
TELEGRAM_API_ID=12345678
TELEGRAM_API_HASH=<your-api-hash>
TELEGRAM_PHONE=+15550100001
TG_ACCOUNT_1_API_ID=12345678
TG_ACCOUNT_1_API_HASH=<your-api-hash>
TG_ACCOUNT_1_PHONE_NUMBER=+15550100001
TG_ACCOUNT_2_API_ID=87654321
TG_ACCOUNT_2_API_HASH=<your-api-hash>
TG_ACCOUNT_2_PHONE_NUMBER=+15550100002
TG_ACCOUNT_2_CHAT_TYPES=groups,channels
DB_TYPE=postgresql
POSTGRES_PASSWORD=change-me
VIEWER_USERNAME=admin
VIEWER_PASSWORD=choose-a-long-password
```

The same 432-line compose file, with `DB_TYPE` and the `POSTGRES_*` lines repeated in both service blocks. 9.x has no way to read a secret from a file.

#### Two accounts, PostgreSQL, secrets in files, v10

`telegram.env`:

```dotenv
TG_ACCOUNT_1_API_ID=12345678
TG_ACCOUNT_1_API_HASH_FILE=/run/secrets/tg1_hash
TG_ACCOUNT_1_PHONE_NUMBER=+15550100001
TG_ACCOUNT_2_API_ID=87654321
TG_ACCOUNT_2_API_HASH_FILE=/run/secrets/tg2_hash
TG_ACCOUNT_2_PHONE_NUMBER=+15550100002
TG_ACCOUNT_2_CHAT_TYPES=groups,channels
```

`.env`:

```dotenv
DB_TYPE=postgresql
POSTGRES_HOST=postgres
POSTGRES_USER=telegram
POSTGRES_DB=telegram_backup
POSTGRES_PASSWORD_FILE=/run/secrets/pg_password
VIEWER_USERNAME=admin
VIEWER_PASSWORD_FILE=/run/secrets/viewer_password
```

The `x-hardening` block is the same as in the one-account example.

```yaml
services:
  telegram-backup:
    <<: *hardening
    image: drumsergio/telegram-archive:10.0.0
    env_file:
      - { path: .env, required: false }
      - { path: telegram.env, required: false }
    environment:
      VIEWER_HOST: ${VIEWER_HOST:-telegram-viewer}
      VIEWER_PORT: ${VIEWER_PORT:-8000}
    secrets: [tg1_hash, tg2_hash, pg_password]
    volumes: ["./data:/data"]
    depends_on: [postgres]

  telegram-viewer:
    <<: *hardening
    image: drumsergio/telegram-archive-viewer:10.0.0
    ports: ["127.0.0.1:8000:8000"]
    environment:  # generated viewer allowlist, abridged
      VIEWER_HOST: 0.0.0.0
      VIEWER_PORT: "8000"
      DB_TYPE:
      POSTGRES_HOST:
      POSTGRES_USER:
      POSTGRES_DB:
      POSTGRES_PASSWORD_FILE:
      VIEWER_USERNAME:
      VIEWER_PASSWORD_FILE:
    secrets: [pg_password, viewer_password]
    volumes: ["./data/backups:/data/backups"]
    depends_on: [postgres]

  postgres:
    image: postgres:18-alpine
    environment:
      POSTGRES_USER: telegram
      POSTGRES_DB: telegram_backup
      POSTGRES_PASSWORD_FILE: /run/secrets/pg_password
    secrets: [pg_password]
    volumes: ["./data/postgres:/var/lib/postgresql"]

secrets:
  tg1_hash:        { file: ./secrets/tg1_hash }
  tg2_hash:        { file: ./secrets/tg2_hash }
  pg_password:     { file: ./secrets/pg_password }
  viewer_password: { file: ./secrets/viewer_password }
```

The viewer mounts only its own and shared secrets. Its generated environment list excludes backup-only names even when a legacy `.env` contains them. The backup sees the viewer password file setting but never opens it.

## Migration

**Before changing the two image tags**, run `config check --for 10` in the final 9.x minor. Write an explicit `true` or `false` for any flag whose meaning would change. For example, `ALLOW_ANONYMOUS_VIEWER=1` stops startup until you choose. Keep a backup and the old Compose and environment files. **Narrow the viewer mount before upgrading, even if you keep your 9.x Compose file.** Replace the viewer’s `./data:/data` with `./data/backups:/data/backups`. Mount any separate database and media directories at the same paths in both containers. For example, if `BACKUP_PATH=/data` and the database lives under `/data/backups`, also mount `./data/media:/data/media` in the viewer. Keep the account directory outside every viewer mount. Both containers use UID 1000, so filesystem modes alone cannot separate them. Check the resolved mounts with `docker compose config` locally and keep its output private.

Keep a custom `VIEWER_HOST` and `VIEWER_PORT` as the backup’s push destination. The viewer binds independently to `0.0.0.0:8000` in the stock stack. When the checks pass, change both image tags to `10.0.0` and run `docker compose up -d`.

1. The old `command:` lines still run (item 3 in the ranked list).
2. Every 9.x name is translated in memory on every start, with the 9.x precedence.
3. The startup report lists what was translated, ignored or derived.
4. Existing Telegram logins are imported, and the old session files stay as they were (item 5).
5. The database schema stays at revision 044 (item 2), so 9.14.2 can still open the archive.

**Adopting the new compose file is optional and separate.** Run `config migrate` on the backup. Move all `TELEGRAM_*`, `TG_ACCOUNT_*`, proxy credentials, transcription provider keys and backup webhook secrets to `telegram.env`. Put only shared and viewer settings in `.env`. Fill the commented placeholders privately before switching. Compare `config show` and run `config check` in each container. Test the viewer environment with an unsplit 9.x file and verify that even then no backup-only name or file reference reaches it.

For native installs starting outside the old checkout, use `--env-file /path/to/checkout/.env` before the command. Check the reported source before enabling scheduled runs. A warning about a skipped checkout file applies to optional settings too.

**Upgrade both containers together.** Stop both, change both tags, start both. A v10 backup with a 9.x viewer, or the reverse, is not supported. They share one database, one push secret and one push endpoint.

**Rollback to 9.14.2**

1. Run `config check --for 9` in both 10.0 containers. Resolve the warnings for settings you plan to keep, then stop both containers.
2. Restore the 9.x Compose and environment files and pin both images to `9.14.2`. Before starting either service, replace `./data:/data` under `telegram-viewer` with `./data/backups:/data/backups`. SQLite needs write access there. Keep separate database and media mounts at their original paths. Only the backup should mount the account directory.
3. Set `SESSION_DIR: /tmp/session` in the **viewer service only** and keep its `/tmp` tmpfs. The 9.14.2 viewer creates this directory at startup. Check the resolved mounts locally with `docker compose config` and keep the output private. Make sure no viewer mount includes the backup’s session files.
4. Before starting either service, update the restored environment with the current credentials, including `VIEWER_PASSWORD`, and any other settings you want to keep. Use the 9.x names and formats below. Leave revoked credentials disabled. `config check --for 9` reports differences without editing files.
5. From the restored Compose directory, run the rollback script from your 10.0 checkout. Keep all other viewer instances and backup jobs stopped. For PostgreSQL, keep the database server running.

    ```sh
    sh /path/to/v10/scripts/rollback-viewer.sh --revoke-all
    ```

    The script uses the restored viewer’s database settings to revoke all viewer logins. It also removes the record of 10.0’s last clean stop, so a later return to 10.0 clears stored push subscriptions at its first start. It starts the 9.14.2 viewer only after confirming the change committed and the session table is empty. It leaves share links and archived messages intact. If the check fails, keep both services stopped and correct the reported problem. Do not start an old viewer directly on a database that 10.0 has used.

    For a native installation, stop both applications, activate the 9.14.2 Python environment and export the restored viewer’s database settings. The helper reads the process environment. It does not load a local `.env` file. From the 9.14.2 checkout, run the helper before starting the viewer.

    ```sh
    python - --revoke-all < /path/to/v10/scripts/prepare_viewer_rollback.py
    ```

    Start the viewer only if the command exits with status 0. A failed check may mean the database is missing, the revision differs from 044 or another viewer is still writing. Confirm the database and stop any remaining writers before retrying. Do not change the revision stamp by hand.

6. Everyone must sign in to the viewer again. Check the archive and access rules before restarting the backup. The archive stays at revision 044.

| 10.0 setting | What 9.14.2 needs |
| --- | --- |
| A value supplied through `NAME_FILE` | Supply the setting through its original environment variable |
| Global `CHAT_TYPES=none` | Write `CHAT_TYPES=` to keep the selection empty |
| IDs separated by line breaks alone | Separate the IDs with commas |

**Unraid.** The Community Applications templates are forms of environment variables, so they keep working. Before the release they move from `latest` to a `9` tag (item 1). When a user moves to `10`, the templates gain optional `_FILE` fields and the narrower viewer mount. The upgrade and rollback are rehearsed as two separate containers before release: UID 1000 folders, the backup alone holding sessions, one-off `auth`, no command set, and both `config check` runs. On Unraid the backup reaches the viewer through the configured `VIEWER_HOST`, not compose service names.

## Breaking-change candidates

Ranked by value against risk. Each item is something an existing install depends on, changed on purpose, with an automatic way across.

| Rank | Change | Value | Risk |
|---|---|---|---|
| 1 | Keep Unraid on 9.x: stop `latest` from following `main` | High | Low |
| 2 | Add no schema revision in 10.0 | High | Low |
| 3 | Accept the 9.x command lines in the v10 image | High | Low |
| 4 | One `auth` command for every first login | High | Low |
| 5 | Import existing Telegram logins | High | Medium |
| 6 | One Dockerfile, both image names, a built-in health check | Medium | Low |
| 7 | PyPI ships the binary, and the Python import API retires | High | Medium |
| 8 | Port `copy-db` and retire the one-time scripts | Medium | Low |
| 9 | Read the wallpaper from a data path | Medium | Low |
| 10 | One log format, no query strings | Medium | Low |
| 11 | Store viewer session tokens hashed | Medium | Low |
| 12 | Keep the 9.x schedule meaning, and warn | Medium | Low |
| 13 | One webhook date format | Medium | Low |
| 14 | Explicit API timestamps and booleans | Medium | Medium |
| 15 | Drop `/docs` and `/redoc`, and freeze `/openapi.json` | Low | Low |
| 16 | Refuse settings the new Telegram client cannot honour | Low | Low |
| 17 | Retire the SpacetimeDB design note | Low | Low |

### 1. Keep Unraid on 9.x until users choose v10

- Today: `latest` is rebuilt from every push to `main` (`.github/workflows/docker-publish.yml:170`), and the Unraid templates install `latest` (`docs/getting-started/unraid.md:43-47`). Merging the switch would ship unreleased v10 to every Unraid install that auto-updates. No tag means "stay on 9".
- Change: publish `edge` from `main`. The highest stable release owns `latest`. Each major and minor tag follows the highest stable version in that line. A later 9.x patch can update `9` while `latest` stays on 10.x. Publish the last 9.x minor first. Verify that both images under `9` include linux/amd64 and linux/arm64, then move the Unraid templates to `9` before the switch lands.
- Impact and migration: automatic through Community Applications. Compose users already pin versions.

### 2. Add no schema revision in 10.0

- Today: "Migrations only go forward. You cannot downgrade" (`docs/operations/upgrading.md:35`). The rewrite plan requires a tested rollback. The first v10 schema change would end it for good.
- Change: 10.0.x keeps Alembic revision 044 and writes nothing 9.14.2 cannot read. v10 refuses an unknown future revision without touching the archive. Schema cleanup, such as dropping the 7.x `allowed_chat_ids` column, waits for 10.1. `telegram-archive migrate --status` replaces `alembic current` in the docs.
- Impact: a failed upgrade costs a tag change back, not a restore.

### 3. Accept the 9.x command lines in the v10 image

- Today: every deployment calls Python by name. The stock compose runs `["python", "-m", "telegram_archive", "schedule"]` (`docker-compose.yml:15`). The viewer image runs `uvicorn telegram_archive.web.main:app` (`Dockerfile.viewer:69`). The docs use `python -m telegram_archive <command>` and `alembic current`. On the one-image Rust branch ([PR #688](https://github.com/GeiserX/Telegram-Archive/pull/688)), `telegram-archive python -m …` is rejected and the container restarts in a loop.
- Change: the binary maps these exact forms, with one deprecation line: `python[3] -m telegram_archive|src [args]`, `python -m telegram_archive.<module>` including `.setup_auth`, `uvicorn …:app --host H --port P`, `alembic current|upgrade head`, `python scripts/auth_noninteractive.py send|verify`, and the two health check scripts. `python`, `uvicorn` and `alembic` are symlinks to the binary, so `docker compose exec` commands keep working. Any other form exits 2 and names the v10 command. An unknown command never runs a backup. Add `--version`. Remove the mapping in v11.
- Impact: existing compose files, Unraid templates, cron jobs and copied commands keep working.

### 4. One `auth` command for every first login

- Today: `init_auth.sh:20` runs `auth`, but `init_auth.bat:22` runs `setup_auth`, which has no QR login. `scripts/auth_noninteractive.py` handles one account only, names the service `backup` instead of `telegram-backup`, and takes the 2FA password as an argument, so it lands in shell history. [PR #688](https://github.com/GeiserX/Telegram-Archive/pull/688) refuses `--qr`, the fallback that [#590](https://github.com/GeiserX/Telegram-Archive/issues/590) needed.
- Change: `telegram-archive auth` covers `--account N` (default: every account not yet signed in), `--qr`, and a two-step mode for headless installs (`--send-code`, then `--code CODE`). The 2FA password comes from a prompt, standard input or a file, never an argument. The phone check applies everywhere. Both `init_auth` scripts call it.
- Impact: one documented path. Multi-account and headless installs get a non-interactive login for the first time. Old helper calls go through item 3's mapping.

### 5. Import existing Telegram logins

- Today: each login is a Telethon session file. The Rust client branch refuses other session formats ([PR #693](https://github.com/GeiserX/Telegram-Archive/pull/693), `rust/crates/ta-telegram/README.md:8`), so every account would sign in again: a code or QR scan, plus the 2FA password. [PR #688](https://github.com/GeiserX/Telegram-Archive/pull/688) shows an import is feasible (`src/telegram/connection.rs:186-247`).
- Change: on first start, v10 reads the data centre and auth key from each Telethon session. It writes its own store next to it (for example `SESSION_DIR/<SESSION_NAME>.v10/`, mode 0700) and checks the account against the configured phone. The Telethon file is never changed, so rollback keeps working. If the import fails, v10 stops and prints the `auth` command to run.
- Impact: no new sign-in, no "new login" alert, no 2FA prompt.
- Risk: one auth key used by two clients at once can get it revoked. The docs say to stop 9.x first, and v10 refuses to import while the Telethon file shows recent writes.

### 6. One Dockerfile, both image names, a built-in health check

- Today: two Dockerfiles with different bases and users, three publish workflows, and health checks that run Python scripts. [PR #688](https://github.com/GeiserX/Telegram-Archive/pull/688) merges everything into one image but has no `HEALTHCHECK` and makes `/app` writable by the runtime user, which undoes the fix for [#145](https://github.com/GeiserX/Telegram-Archive/issues/145).
- Change: one multi-stage `Dockerfile` with two final targets from the same build. `drumsergio/telegram-archive` defaults to `schedule`, and `drumsergio/telegram-archive-viewer` defaults to `viewer` on port 8000 and has its own `HEALTHCHECK`. Add `telegram-archive healthcheck --backup|--viewer` with the same variables and exit codes as today. Keep `/app` owned by root and the runtime user at UID 1000.
- Impact: none. Both repository names keep resolving. We keep two images, not one, because the viewer faces the internet and must never receive Telegram credentials.

### 7. PyPI ships the binary, and the Python import API retires

- Today: PyPI has shipped `telegram-archive` since 8.17.0 (#492). `run_backup(config, client=…)` takes a live Telethon client, which cannot cross into a Rust engine without keeping Telethon, and Python, in the process. One downstream user is known (#492).
- Change: publish 10.x as a binary wheel, so `pip install telegram-archive` still puts `telegram-archive` on the path, `viewer` included. A small Python package keeps `__version__` and `run_backup()` as a wrapper around the binary. Importing `Config`, `TelegramBackup` or `telegram_archive.web.main` raises `ImportError` with a link to the upgrade notes. Static binaries go on each GitHub release for people who run the viewer without Docker (#75).
- Impact: command-line users see no change. Library users pin `<10` or switch to the command line.

### 8. Port `copy-db` and retire the one-time scripts

- Today: thirteen Python scripts ship in the backup image. Most fix archives from long-past releases. `fix_media_sizes.py` is documented as broken. The SQLite to PostgreSQL copier skips `avatar_history` (`docs/rust-rewrite/PLAN.md`, Transfer row).
- Change: port the copy as `telegram-archive copy-db --to <url>`, with `avatar_history` and the row-count check. Drop the rest from the v10 image.
- Migration: because the schema stays at 044, anyone who needs an old fixer runs it from the 9.14.2 image on the same data: `docker run --rm -v ./data:/data drumsergio/telegram-archive:9.14.2 python scripts/<name>.py`.

### 9. Read the wallpaper from a data path

- Today: `VIEWER_CHAT_BACKGROUND` must name a file that users bind-mount into the image's static folder. [PR #688](https://github.com/GeiserX/Telegram-Archive/pull/688) serves assets from another folder, so a mounted wallpaper is silently ignored after the upgrade.
- Change: look for the file as an absolute path, then under `<data dir>/viewer/`, then at the two legacy mount paths (with one deprecation line), then in the static folder.

### 10. One log format, no query strings

- Today: logger names are Python module paths, and they change with Rust anyway. The viewer's access log includes query strings, so search terms reach the container log, against the log privacy fixes of [#272](https://github.com/GeiserX/Telegram-Archive/issues/272) and [#274](https://github.com/GeiserX/Telegram-Archive/issues/274).
- Change: RFC 3339 time with offset, a stable target such as `telegram_archive.backup`, the level and the message. The access log records method, path without query, status and duration. `LOG_FORMAT=json` for log collectors. Keep the message texts the troubleshooting docs quote, or update those docs in the same release.

### 11. Store viewer session tokens hashed

- Today: the `viewer_auth` cookie is stored as plain text in `viewer_sessions` (`telegram_archive/web/main.py:1208`). Anyone with a copy of the database holds working login cookies.
- In 10.0, store the literal prefix `sha256:` followed by the unpadded base64url encoding of the SHA-256 digest of the cookie’s UTF-8 bytes. The stored value is 50 characters and fits the existing 64-character column. The prefix is mandatory. The 43-character digest alone would match the legacy cookie format.
- On first start, convert existing rows so viewers stay signed in. The updated 9.x startup check rejects tagged rows. The published 9.14.2 image predates that check, so the rollback command revokes all viewer logins and verifies the result before starting it. Everyone must sign in again.

### 12. Keep the 9.x schedule meaning, and warn

- Today: `SCHEDULE` follows APScheduler: weekday `0` is Monday, not Sunday as in crontab (`telegram_archive/scheduler.py:268-286`). The plan suggests a crontab-style crate, which would move a `0 3 * * 0` backup from Monday to Sunday with no error. The Rust branch already ports the APScheduler meaning ([PR #693](https://github.com/GeiserX/Telegram-Archive/pull/693), `rust/crates/ta-schedule/src/cron.rs`).
- Change: keep the APScheduler meaning, record it in the plan, and warn at startup when an expression would mean something else under crontab, showing the name form (`mon`).

### 13. One webhook date format

- Today: `{date}` has an offset and no microseconds for `message_edited`, but no offset and microseconds for `message_deleted` (`docs/configuration/event-webhook.md:77`, `:93`).
- Change: both use RFC 3339 UTC with an explicit offset and fixed precision.

### 14. Explicit API timestamps and booleans

- Today: `stats_calculated_at` has no offset, `last_update_at` has one, and `active_since` is in the backup's local time with no offset (`docs/reference/api.md:166-188`). The share token response returns `"no_download": 1` where `/auth/token` returns `false`.
- Change: every timestamp carries a UTC offset and every boolean is a JSON boolean. Update the viewer's own JavaScript in the same release. Record each changed field in the parity harness and check the iOS client before switching.

The iOS client at `0892e19a` accepts 9.x integer flags and 10.0 booleans. Its message, chat and search checks passed with UTC timestamps. The edit indicator handled null and both encodings of true and false. iOS 0.2.6 with `0892e19a` must be live on the App Store before v10 ships.

### 15. Drop `/docs` and `/redoc`, and freeze `/openapi.json`

`/docs` and `/redoc` render blank under the viewer's content security policy (`docs/reference/api.md:12`). Remove them. Serve `/openapi.json` from a checked-in document that a test compares with the route list.

### 16. Refuse settings the new Telegram client cannot honour

The Rust Telegram client has no separate remote DNS switch for SOCKS proxies, but 9.x accepts `TELEGRAM_PROXY_RDNS=true`. v10 stops at startup on any setting it cannot honour and names it. It never ignores one silently.

### 17. Retire the SpacetimeDB design note

`docs/SPACETIMEDB-MODE.md` is parked, and its design assumes the archiver stays Python. Mark it superseded under `docs/design/`.

### Defects on the Rust branches that a release would ship today

These are not design choices. Fix them before either branch becomes 10.0.0:

- The two Rust lines contradict each other and the plan. [PR #688](https://github.com/GeiserX/Telegram-Archive/pull/688) builds one image, imports Telethon sessions and refuses QR login. [PR #689](https://github.com/GeiserX/Telegram-Archive/pull/689) to [PR #693](https://github.com/GeiserX/Telegram-Archive/pull/693) have QR login but refuse to import sessions. Neither maps the 9.x command lines. Items 3 to 6 settle each of these whichever line ships.
- [PR #688](https://github.com/GeiserX/Telegram-Archive/pull/688) has no `HEALTHCHECK`, and `/app` is owned by the runtime user. Its help text still says `python -m telegram_archive`, `scripts/healthcheck.sh` needs `python3` on the host, and its compose file points at a local image tag.
- [PR #688](https://github.com/GeiserX/Telegram-Archive/pull/688) writes the converted login, which holds the auth key, to `<name>.json`. It must be created with mode 0600 in a 0700 folder.
- `ta-config`'s `from_env` creates directories before validation finishes, and [PR #693](https://github.com/GeiserX/Telegram-Archive/pull/693)'s `config` command exits 0 on an invalid configuration.

### Considered and rejected

| Idea | Why not |
|---|---|
| A TOML or YAML configuration file | Unraid has only env fields. Env would still be needed, so users get two sources. None of the reported pain needs it |
| Deployment settings stored in the database and edited in the viewer | A UI value that beats compose is the Vaultwarden trap. It also needs a second read path for `config show` |
| One `DATABASE_URL` for everything | Turns a plain SQLite path into a secret-typed URL and invents precedence 9.x does not have |
| Moving display and login policy settings into the viewer | A product feature with schema and rollback cost. It is not needed to fix configuration |
| Generating a viewer admin and logging its password | Changes every viewer left without a login on purpose, and puts a working password in retained logs |
| A SQLite outbox table instead of the HTTP push | A realtime redesign to save three variables |
| `accounts.json` written by `auth` | A second home for credentials |
| Destructive `*_DELETE_EXISTING` flags as `prune` commands | The right direction, but it stops existing automation. Revisit after 10.0 |
| Chat selection in the viewer | The right home for long id lists, but a product feature. It comes after the switch |
| Every 9.x warning fallback becomes an error | Breaks the tag-only upgrade |
| Versioning the API under `/api/v1` | Breaks every script and the viewer's own calls for no gain |
| Renaming commands or unifying flags | Change for its own sake |
| Changing the data layout | Every install depends on it and no user gains |
| PostgreSQL as the default | SQLite suits the single-host case, and Rust supports both |
| Backup and viewer in one container | The viewer faces the internet and must never hold Telegram credentials |
| `PUID`/`PGID` with a root start | Needs root and capabilities at start, against `cap_drop: ALL` |
| Crontab weekday numbering | Moves numeric-weekday backups by one day with no error |
| Dropping old-archive migrations | Already ported. Dropping them strands 7.x installs |

## Decisions

1. Keep settings in environment variables. Compose supplies shared settings from `.env` and backup credentials from `telegram.env`.
2. Pin the Unraid templates to `9` and reserve `latest` for releases before switching the images.
3. Keep database revision 044 throughout 10.0.x so 9.14.2 can reopen an upgraded archive.
4. Require automatic login continuity on first start for existing Telethon users. Keep fresh sign-in available.
5. Build both images from one Dockerfile and one binary. Run as UID 1000 with a root-owned `/app`. Default to `schedule` for backup and `viewer` for the viewer, each with its own health check.
6. Keep an empty `CHAT_TYPES` selection empty and warn about it.
7. Stop startup if a boolean such as `ALLOW_ANONYMOUS_VIEWER=1` would change meaning. Require an explicit choice.
8. Translate 9.x names and commands with a notice throughout v10. Remove the aliases in v11.
9. Ship a final 9.x minor that previews the same migration report as the Rust command.
10. Distribute the Rust binary on PyPI. Python library callers must stay on 9.x or switch to the CLI.
11. Store viewer session tokens as `sha256:` followed by the unpadded base64url SHA-256 digest in 10.0. A rollback requires a fresh viewer login.
12. Use timestamps with explicit UTC offsets and JSON booleans in 10.0. Document each difference from 9.x and verify the iOS client.
13. Plan viewer-based chat selection for a later 10.x minor.

## Appendix: every configuration input

One row per name or pattern on `main` (9.14.2). "First read at" is the first place the code reads it. Flag codes: DUP (two names for one setting), ALIAS (legacy alias), NAMING (inconsistent name), UNDOC (undocumented), SECRET, PACKED (a list or JSON in one string), PERCHAT (per-chat or per-account setting), CONFLICT (interacts with another setting), DEADDOC (documented but read by nothing).

| Name | Type | Default | Read by | First read at | Documented | Flags |
|---|---|---|---|---|---|---|
| ALEMBIC_CONFIG | path | `/app/telegram_archive/alembic.ini` in backup image | backup / Alembic CLI | Dockerfile:66 | env reference | — |
| ALLOW_ANONYMOUS_VIEWER | bool | `false` | viewer | telegram_archive/web/main.py:837 | env reference | NAMING, CONFLICT |
| AUTH_PROXY_ADMIN_USERS | CSV list | empty | viewer | telegram_archive/web/main.py:843 | env reference | PACKED, CONFLICT |
| AUTH_PROXY_DEFAULT_ACCESS | str | `none` | viewer | telegram_archive/web/main.py:844 | env reference | CONFLICT |
| AUTH_PROXY_HEADER | str | empty | viewer | telegram_archive/web/main.py:842 | env reference | CONFLICT |
| AUTH_SESSION_DAYS | int | `30` | viewer | telegram_archive/web/main.py:851 | env reference | — |
| AVATAR_REFRESH_HOURS | n/a | removed; ignored | none | not read anywhere | env reference | DEADDOC |
| BACKOFF_MAX_SECONDS | float | `300.0` | backup | telegram_archive/connection.py:58 | env reference | — |
| BACKOFF_MIN_SECONDS | float | `2.0` | backup | telegram_archive/connection.py:57 | env reference | — |
| BACKUP_PATH | path | `/data/backups`; compose: fixed at `/data/backups` | both | scripts/auth_noninteractive.py:30 | env reference | — |
| BATCH_SIZE | int | `100` | backup | telegram_archive/config.py:820 | env reference | — |
| CHANNELS_EXCLUDE_CHAT_IDS | CSV list | empty | backup | telegram_archive/config.py:888 | env reference | PACKED, PERCHAT, CONFLICT |
| CHANNELS_INCLUDE_CHAT_IDS | CSV list | empty | backup | telegram_archive/config.py:887 | env reference | PACKED, PERCHAT, CONFLICT |
| CHANNELS_INCLUDE_FOLDER_IDS | CSV list | empty | backup | telegram_archive/config.py:914 | env reference | PACKED, PERCHAT, CONFLICT |
| CHAT_IDS | CSV list | empty | backup | telegram_archive/config.py:854 | env reference | PACKED, PERCHAT, CONFLICT |
| CHAT_TYPES | CSV list | `private,groups,channels` | backup | telegram_archive/config.py:861 | env reference | PACKED, CONFLICT |
| CHECKPOINT_INTERVAL | int | `1` | backup | telegram_archive/config.py:823 | env reference | — |
| CORS_ORIGINS | CSV list | `*` | viewer | telegram_archive/web/main.py:722 | env reference | PACKED |
| DATABASE_DIR | path | unset | both | scripts/migrate-sqlite-to-postgres.py:80 | env reference | NAMING, CONFLICT |
| DATABASE_PATH | path | unset | both | scripts/migrate-sqlite-to-postgres.py:76 | env reference | DUP, NAMING, CONFLICT |
| DATABASE_TIMEOUT | float | `60.0` | both | telegram_archive/config.py:833 | env reference | — |
| DATABASE_URL | str | unset | both | scripts/migrate-sqlite-to-postgres.py:114 | env reference | SECRET, CONFLICT |
| DB_ECHO | bool | `false` | both | telegram_archive/db/base.py:137 | env reference | NAMING |
| DB_PATH | path | `BACKUP_PATH/telegram_backup.db`; compose: `/data/backups/telegram_backup.db` | both | scripts/migrate-sqlite-to-postgres.py:86 | env reference | DUP, NAMING, CONFLICT |
| DB_TYPE | str | `sqlite` | both | scripts/migrate_media_paths.py:182 | env reference | NAMING, CONFLICT |
| DEDUPLICATE_MEDIA | bool | `true` | backup | telegram_archive/config.py:1218 | env reference | — |
| DELETION_MODE | str | `soft` | backup | telegram_archive/config.py:1055 | env reference | CONFLICT |
| DIALOG_FLOOD_SLEEP_THRESHOLD | int | `60` | backup | telegram_archive/config.py:783 | env reference | — |
| DISPLAY_CHAT_IDS | CSV list | empty | viewer | telegram_archive/config.py:1253 | env reference | NAMING, PACKED, PERCHAT |
| DOWNLOAD_CHAT_DESCRIPTION | bool | `false` | backup | telegram_archive/config.py:764 | env reference | — |
| DOWNLOAD_DOCUMENT_MIME_TYPES | CSV list | empty, every document | backup | telegram_archive/config.py:742 | env reference | PACKED, CONFLICT |
| DOWNLOAD_MEDIA | bool | `true` | backup | telegram_archive/config.py:729 | env reference | CONFLICT |
| DOWNLOAD_MEDIA_TYPES | CSV list | empty, every type | backup | telegram_archive/config.py:734 | env reference | PACKED, CONFLICT |
| DOWNLOAD_TIMEOUT_SECONDS | int | `3600` | backup | telegram_archive/config.py:770 | env reference | — |
| DOWNLOAD_YOUTUBE_VIDEOS | bool | `false` | backup | telegram_archive/config.py:940 | env reference | CONFLICT |
| ENABLE_LISTENER | bool | `true` | backup | telegram_archive/config.py:1034 | env reference | CONFLICT |
| ENABLE_NOTIFICATIONS | bool | `false` | viewer | telegram_archive/config.py:1270 | env reference | NAMING, CONFLICT |
| EVENT_WEBHOOK_BODY_TEMPLATE | str | empty, the built-in JSON body | backup | telegram_archive/config.py:1125 | env reference | CONFLICT |
| EVENT_WEBHOOK_CHAT_IDS | CSV list | empty, all chats | backup | telegram_archive/config.py:1566 | env reference | PACKED, PERCHAT, CONFLICT |
| EVENT_WEBHOOK_ENABLED | bool | `false` | backup | telegram_archive/config.py:1119 | env reference | CONFLICT |
| EVENT_WEBHOOK_EVENTS | CSV list | `message_edited,message_deleted` | backup | telegram_archive/config.py:1559 | env reference | PACKED, CONFLICT |
| EVENT_WEBHOOK_HEADERS | JSON object | empty, and `Content-Type: application/json; charset=utf-8` is added | backup | telegram_archive/config.py:1542 | env reference | SECRET, PACKED, CONFLICT |
| EVENT_WEBHOOK_METHOD | str | `POST` | backup | telegram_archive/config.py:1121 | env reference | CONFLICT |
| EVENT_WEBHOOK_URL | str | empty | backup | telegram_archive/config.py:1120 | env reference | SECRET, CONFLICT |
| EXCLUDE_CHAT_IDS | CSV list | empty | backup | telegram_archive/config.py:877 | env reference | DUP, ALIAS, PACKED, PERCHAT, CONFLICT |
| EXCLUDE_DELETE_EXISTING | bool | `false` | backup | telegram_archive/config.py:894 | env reference | CONFLICT |
| FILL_GAPS | bool | `false` | backup | telegram_archive/config.py:1028 | env reference | — |
| FLOOD_WAIT_LOG_THRESHOLD | int | `10` | backup | telegram_archive/telegram_backup.py:164 | env reference | — |
| FOLLOW_CHAT_MIGRATIONS | bool | `false` | backup | telegram_archive/config.py:1206 | env reference | CONFLICT |
| FORENSIC_MODE | n/a | never implemented; ignored | none | not read anywhere | env reference | DEADDOC |
| GAP_THRESHOLD | int | `50` | backup | telegram_archive/config.py:1029 | env reference | — |
| GLOBAL_EXCLUDE_CHAT_IDS | CSV list | empty | backup | telegram_archive/config.py:877 | env reference | DUP, PACKED, PERCHAT, CONFLICT |
| GLOBAL_INCLUDE_CHAT_IDS | CSV list | empty | backup | telegram_archive/config.py:874 | env reference | DUP, PACKED, PERCHAT, CONFLICT |
| GLOBAL_INCLUDE_FOLDER_IDS | CSV list | empty | backup | telegram_archive/config.py:910 | env reference | DUP, PACKED, PERCHAT, CONFLICT |
| GROUPS_EXCLUDE_CHAT_IDS | CSV list | empty | backup | telegram_archive/config.py:885 | env reference | PACKED, PERCHAT, CONFLICT |
| GROUPS_INCLUDE_CHAT_IDS | CSV list | empty | backup | telegram_archive/config.py:884 | env reference | PACKED, PERCHAT, CONFLICT |
| GROUPS_INCLUDE_FOLDER_IDS | CSV list | empty | backup | telegram_archive/config.py:913 | env reference | PACKED, PERCHAT, CONFLICT |
| HASH_ALGORITHM | n/a | never implemented; ignored | none | not read anywhere | env reference | DEADDOC |
| HEALTHCHECK_URL | str | `http://127.0.0.1:8000/api/health` | viewer | scripts/healthcheck_viewer.py:18 | env reference | — |
| HEARTBEAT_FILE | path | `/tmp/telegram-archive.heartbeat` | backup | scripts/healthcheck_backup.py:19 | env reference | CONFLICT |
| HEARTBEAT_MAX_AGE_SECONDS | int | `180` | backup | scripts/healthcheck_backup.py:20 | env reference | CONFLICT |
| INCLUDE_CHAT_IDS | CSV list | empty | backup | telegram_archive/config.py:874 | env reference | DUP, ALIAS, PACKED, PERCHAT, CONFLICT |
| INCLUDE_FOLDER_IDS | CSV list | empty | backup | telegram_archive/config.py:910 | env reference | DUP, ALIAS, PACKED, PERCHAT, CONFLICT |
| INTERNAL_PUSH_SECRET | str | unset. With SQLite, the processes create and share a `.push-secret` file beside the database. | both | telegram_archive/realtime.py:54 | env reference | SECRET, CONFLICT |
| LISTEN_ALBUMS | n/a | removed; ignored | none | not read anywhere | env reference | DEADDOC |
| LISTEN_CHAT_ACTIONS | bool | `true` | backup | telegram_archive/config.py:1071 | env reference | CONFLICT |
| LISTEN_DELETIONS | bool | `false` | backup | telegram_archive/config.py:1051 | env reference | CONFLICT |
| LISTEN_EDITS | bool | `true` | backup | telegram_archive/config.py:1047 | env reference | CONFLICT |
| LISTEN_NEW_MESSAGES | bool | `true` | backup | telegram_archive/config.py:1062 | env reference | CONFLICT |
| LISTEN_NEW_MESSAGES_MEDIA | bool | `true` | backup | telegram_archive/config.py:1067 | env reference | CONFLICT |
| LISTEN_REACTIONS | bool | `true` | backup | telegram_archive/config.py:1079 | env reference | CONFLICT |
| LOG_CHAT_TITLES | bool | `false` | backup | telegram_archive/config.py:965 | env reference | — |
| LOG_LEVEL | str | `INFO` | backup | telegram_archive/config.py:958 | env reference | — |
| MASS_OPERATION_BUFFER_DELAY | float | `2.0` | backup | telegram_archive/config.py:1249 | env reference | — |
| MASS_OPERATION_THRESHOLD | int | `10` | backup | telegram_archive/config.py:1236 | env reference | CONFLICT |
| MASS_OPERATION_WINDOW_SECONDS | int | `30` | backup | telegram_archive/config.py:1237 | env reference | CONFLICT |
| MAX_FLOOD_RETRIES | int | `5` | backup | telegram_archive/connection.py:55 | env reference | — |
| MAX_FLOOD_WAIT_SECONDS | int | `3600` | backup | telegram_archive/connection.py:56 | env reference | — |
| MAX_MEDIA_SIZE_MB | int | `100` | backup | telegram_archive/config.py:730 | env reference | NAMING |
| MAX_WS_CONNECTIONS | int | `200` | viewer | telegram_archive/web/main.py:122 | env reference | — |
| MAX_WS_SUBSCRIPTIONS_PER_CONNECTION | int | `16` | viewer | telegram_archive/web/main.py:123 | env reference | — |
| MEDIA_FLOOD_SLEEP_THRESHOLD | int | `60` | backup | telegram_archive/config.py:774 | env reference | — |
| MEDIA_MAX_DOWNLOAD_ATTEMPTS | int | `5` | both | telegram_archive/config.py:795 | env reference | NAMING |
| MEDIA_MAX_FILENAME_BYTES | int | `143` | backup | telegram_archive/config.py:790 | env reference | NAMING |
| MEDIA_OPEN_CMD | str | empty | viewer | telegram_archive/config.py:767 | env reference | — |
| MEDIA_OPEN_PATH_CMD | str | empty | viewer | telegram_archive/config.py:768 | env reference | — |
| MEDIA_PATH | path | `/data/backups/media` | script | scripts/migrate_media_paths.py:335 | env reference | CONFLICT |
| MEDIA_REFRESH_MAX_ATTEMPTS | int | `3` | backup | telegram_archive/telegram_backup.py:175 | env reference | — |
| MEDIA_REFRESH_TIMEOUT_SECONDS | int | `120` | backup | telegram_archive/telegram_backup.py:177 | env reference | — |
| OIDC_ADMIN_USERS | CSV list | empty | viewer | telegram_archive/web/oidc.py:84 | env reference | PACKED, CONFLICT |
| OIDC_CLIENT_ID | str | empty | viewer | telegram_archive/web/oidc.py:72 | env reference | CONFLICT |
| OIDC_CLIENT_SECRET | str | empty | viewer | telegram_archive/web/oidc.py:73 | env reference | SECRET, CONFLICT |
| OIDC_DEFAULT_ACCESS | str | `none` | viewer | telegram_archive/web/oidc.py:86 | env reference | CONFLICT |
| OIDC_ISSUER | str | empty | viewer | telegram_archive/web/oidc.py:71 | env reference | CONFLICT |
| OIDC_REDIRECT_URI | str | empty | viewer | telegram_archive/web/oidc.py:74 | env reference | CONFLICT |
| OIDC_SCOPES | space-separated list | `openid email profile` | viewer | telegram_archive/web/oidc.py:82 | env reference | PACKED, CONFLICT |
| OIDC_USERNAME_CLAIM | str | `email` | viewer | telegram_archive/web/oidc.py:83 | env reference | CONFLICT |
| OIDC_USER_MAP | packed pair list | empty | viewer | telegram_archive/web/oidc.py:85 | env reference | PACKED, CONFLICT |
| PARALLEL_DOWNLOAD_CONNECTIONS | int | `4` | backup | telegram_archive/config.py:811 | env reference | CONFLICT |
| PARALLEL_DOWNLOAD_ENABLED | bool | `false` | backup | telegram_archive/config.py:805 | env reference | — |
| PARALLEL_DOWNLOAD_MIN_SIZE_MB | int | `20` | backup | telegram_archive/config.py:808 | env reference | CONFLICT |
| PARALLEL_DOWNLOAD_PART_SIZE_KB | str | `512` | backup | telegram_archive/config.py:816 | env reference | CONFLICT |
| PATH | path list | `/app/.venv/bin:$PATH` in both images | both image runtimes | Dockerfile:67 | no | UNDOC |
| POSTGRES_DB | str | `telegram_backup` | both | scripts/migrate-sqlite-to-postgres.py:125 | env reference | CONFLICT |
| POSTGRES_HOST | str | `localhost`; compose: `postgres` | both | scripts/migrate-sqlite-to-postgres.py:118 | env reference | CONFLICT |
| POSTGRES_PASSWORD | str | empty | both | scripts/migrate-sqlite-to-postgres.py:124 | env reference | SECRET, CONFLICT |
| POSTGRES_PORT | int | `5432` | both | scripts/migrate-sqlite-to-postgres.py:122 | env reference | CONFLICT |
| POSTGRES_USER | str | `telegram` | both | scripts/migrate-sqlite-to-postgres.py:123 | env reference | CONFLICT |
| PRIORITY_CHAT_IDS | CSV list | empty | backup | telegram_archive/config.py:927 | env reference | PACKED, PERCHAT |
| PRIVATE_EXCLUDE_CHAT_IDS | CSV list | empty | backup | telegram_archive/config.py:882 | env reference | PACKED, PERCHAT, CONFLICT |
| PRIVATE_INCLUDE_CHAT_IDS | CSV list | empty | backup | telegram_archive/config.py:881 | env reference | PACKED, PERCHAT, CONFLICT |
| PRIVATE_INCLUDE_FOLDER_IDS | CSV list | empty | backup | telegram_archive/config.py:912 | env reference | PACKED, PERCHAT, CONFLICT |
| PUSH_NOTIFICATIONS | str | `basic` | viewer | telegram_archive/config.py:1276 | env reference | CONFLICT |
| PYTHON | path/str | `python3` | scripts/release.sh | scripts/release.sh:66 | no | UNDOC |
| PYTHONDONTWRITEBYTECODE | bool/int | `1` in backup image; unset in viewer image | backup Python runtime | Dockerfile:64 | no | UNDOC |
| PYTHONPATH | path list | `/app` in both images | both Python runtimes | Dockerfile:63 | no | UNDOC |
| PYTHONUNBUFFERED | bool/int | `1` in backup image; unset in viewer image | backup Python runtime | Dockerfile:65 | no | UNDOC |
| PYTHON_DOTENV_DISABLED | bool | `false`; Rust accepts `1,true,t,yes,y` to disable dotenv | Rust ta-config (both) | rust/crates/ta-config/src/env.rs:32-51 | no | UNDOC |
| REACTION_DEBOUNCE_SECONDS | float | `1.5` | backup | telegram_archive/config.py:1084 | env reference | CONFLICT |
| REACTION_RESWEEP_BATCH_DELAY_SECONDS | float | `2.0` | backup | telegram_archive/config.py:1106 | env reference | CONFLICT |
| REACTION_RESWEEP_DAYS | float | `0` | backup | telegram_archive/config.py:1092 | env reference | CONFLICT |
| REACTION_RESWEEP_MAX_PER_CHAT | int | `500` | backup | telegram_archive/config.py:1096 | env reference | CONFLICT |
| SCHEDULE | str | `0 3 * * *`; `0 */6 * * *` with `ENABLE_LISTENER=false` | backup | telegram_archive/config.py:1043 | env reference | CONFLICT |
| SECURE_COOKIES | bool/auto | empty, detected | viewer | telegram_archive/web/main.py:1333 | env reference | CONFLICT |
| SESSION_DIR | path | `session` beside `BACKUP_PATH`, so `/data/session` | backup | scripts/auth_noninteractive.py:31 | env reference | — |
| SESSION_NAME | str | `telegram_backup` | backup | scripts/auth_noninteractive.py:32 | env reference | CONFLICT |
| SESSION_PATH | path | unset | script | scripts/restore_chat.py:84 | env reference | DUP, CONFLICT |
| SHOW_STATS | bool | `true` | viewer | telegram_archive/config.py:1303 | env reference | NAMING |
| SKIP_MEDIA_CHAT_IDS | CSV list | empty | backup | telegram_archive/config.py:930 | env reference | PACKED, PERCHAT, CONFLICT |
| SKIP_MEDIA_DELETE_EXISTING | bool | `false` | backup | telegram_archive/config.py:934 | env reference | CONFLICT |
| SKIP_TOPIC_IDS | packed pair list | empty | backup | telegram_archive/config.py:950 | env reference | PACKED, PERCHAT |
| SQLITE_PATH | path | unset | script | scripts/migrate-sqlite-to-postgres.py:72 | env reference | DUP, CONFLICT |
| STATS_CALCULATION_HOUR | int | `3` | viewer | telegram_archive/config.py:1290 | env reference | NAMING, CONFLICT |
| SYNC_DELETIONS_EDITS | bool | `false` | backup | telegram_archive/config.py:1007 | env reference | CONFLICT |
| SYNC_DELETIONS_EDITS_DAYS | float | `0` | backup | telegram_archive/config.py:1012 | env reference | CONFLICT |
| SYNC_DELETIONS_EDITS_OLDER_PER_RUN | int | `0` | backup | telegram_archive/config.py:1018 | env reference | CONFLICT |
| TELEGRAM_API_HASH | str | unset | backup | scripts/auth_noninteractive.py:49 | env reference | SECRET, CONFLICT |
| TELEGRAM_API_ID | int | unset | backup | scripts/auth_noninteractive.py:48 | env reference | CONFLICT |
| TELEGRAM_DEVICE_MODEL | str | `Telegram Archive` | backup | telegram_archive/config.py:265 | env reference | — |
| TELEGRAM_PHONE | str | unset | backup | scripts/auth_noninteractive.py:50 | env reference | NAMING, CONFLICT |
| TELEGRAM_PHONE_CODE_HASH | str | unset | script | scripts/auth_noninteractive.py:83 | env reference | SECRET |
| TELEGRAM_PROXY_ADDR | str | unset | backup | telegram_archive/config.py:156 | env reference | CONFLICT |
| TELEGRAM_PROXY_PASSWORD | str | unset | backup | telegram_archive/config.py:159 | env reference | SECRET, CONFLICT |
| TELEGRAM_PROXY_PORT | int | unset | backup | telegram_archive/config.py:157 | env reference | CONFLICT |
| TELEGRAM_PROXY_RDNS | bool | `false` | backup | telegram_archive/config.py:161 | env reference | CONFLICT |
| TELEGRAM_PROXY_SECRET | str | unset | backup | telegram_archive/config.py:160 | env reference | SECRET, CONFLICT |
| TELEGRAM_PROXY_TYPE | str | unset | backup | telegram_archive/config.py:155 | env reference | CONFLICT |
| TELEGRAM_PROXY_USERNAME | str | unset | backup | telegram_archive/config.py:158 | env reference | CONFLICT |
| TG_ACCOUNT_<N>_API_HASH | str | unset; required for each declared account | backup | telegram_archive/config.py:1674-1695 | env reference | NAMING, SECRET, PERCHAT, CONFLICT |
| TG_ACCOUNT_<N>_API_ID | int | unset; required for each declared account | backup | telegram_archive/config.py:1674-1695 | env reference | NAMING, PERCHAT, CONFLICT |
| TG_ACCOUNT_<N>_CHANNELS_EXCLUDE_CHAT_IDS | CSV list | unset/empty inherits global; literal `none` clears | backup | telegram_archive/config.py:1674-1695 | env reference | PACKED, PERCHAT, CONFLICT |
| TG_ACCOUNT_<N>_CHANNELS_INCLUDE_CHAT_IDS | CSV list | unset/empty inherits global; literal `none` clears | backup | telegram_archive/config.py:1674-1695 | env reference | PACKED, PERCHAT, CONFLICT |
| TG_ACCOUNT_<N>_CHANNELS_INCLUDE_FOLDER_IDS | CSV list | unset/empty inherits global; literal `none` clears | backup | telegram_archive/config.py:1674-1695 | env reference | PACKED, PERCHAT, CONFLICT |
| TG_ACCOUNT_<N>_CHAT_IDS | CSV list | unset/empty inherits global; literal `none` clears | backup | telegram_archive/config.py:1674-1695 | env reference | PACKED, PERCHAT, CONFLICT |
| TG_ACCOUNT_<N>_CHAT_TYPES | CSV enum list | unset/empty inherits global; literal `none` clears | backup | telegram_archive/config.py:1674-1695 | env reference | PACKED, PERCHAT, CONFLICT |
| TG_ACCOUNT_<N>_EXCLUDE_CHAT_IDS | CSV list | unset/empty inherits global; literal `none` clears | backup | telegram_archive/config.py:1674-1695 | env reference | PACKED, PERCHAT, CONFLICT |
| TG_ACCOUNT_<N>_GROUPS_EXCLUDE_CHAT_IDS | CSV list | unset/empty inherits global; literal `none` clears | backup | telegram_archive/config.py:1674-1695 | env reference | PACKED, PERCHAT, CONFLICT |
| TG_ACCOUNT_<N>_GROUPS_INCLUDE_CHAT_IDS | CSV list | unset/empty inherits global; literal `none` clears | backup | telegram_archive/config.py:1674-1695 | env reference | PACKED, PERCHAT, CONFLICT |
| TG_ACCOUNT_<N>_GROUPS_INCLUDE_FOLDER_IDS | CSV list | unset/empty inherits global; literal `none` clears | backup | telegram_archive/config.py:1674-1695 | env reference | PACKED, PERCHAT, CONFLICT |
| TG_ACCOUNT_<N>_INCLUDE_CHAT_IDS | CSV list | unset/empty inherits global; literal `none` clears | backup | telegram_archive/config.py:1674-1695 | env reference | PACKED, PERCHAT, CONFLICT |
| TG_ACCOUNT_<N>_INCLUDE_FOLDER_IDS | CSV list | unset/empty inherits global; literal `none` clears | backup | telegram_archive/config.py:1674-1695 | env reference | PACKED, PERCHAT, CONFLICT |
| TG_ACCOUNT_<N>_LABEL | str | `default` for account 1; `account<N>` otherwise | backup | telegram_archive/config.py:1674-1695 | env reference | PERCHAT |
| TG_ACCOUNT_<N>_PHONE_NUMBER | str | unset; required for each declared account | backup | telegram_archive/config.py:1674-1695 | env reference | NAMING, PERCHAT, CONFLICT |
| TG_ACCOUNT_<N>_PRIORITY_CHAT_IDS | CSV list | unset/empty inherits global; literal `none` clears | backup | telegram_archive/config.py:1674-1695 | env reference | PACKED, PERCHAT, CONFLICT |
| TG_ACCOUNT_<N>_PRIVATE_EXCLUDE_CHAT_IDS | CSV list | unset/empty inherits global; literal `none` clears | backup | telegram_archive/config.py:1674-1695 | env reference | PACKED, PERCHAT, CONFLICT |
| TG_ACCOUNT_<N>_PRIVATE_INCLUDE_CHAT_IDS | CSV list | unset/empty inherits global; literal `none` clears | backup | telegram_archive/config.py:1674-1695 | env reference | PACKED, PERCHAT, CONFLICT |
| TG_ACCOUNT_<N>_PRIVATE_INCLUDE_FOLDER_IDS | CSV list | unset/empty inherits global; literal `none` clears | backup | telegram_archive/config.py:1674-1695 | env reference | PACKED, PERCHAT, CONFLICT |
| TG_ACCOUNT_<N>_SESSION_NAME | str | account 1: SESSION_NAME then `telegram_backup`; account 2+: `telegram_backup_account<N>` | backup | telegram_archive/config.py:1674-1695 | env reference | PERCHAT, CONFLICT |
| TG_ACCOUNT_<N>_SKIP_MEDIA_CHAT_IDS | CSV list | unset/empty inherits global; literal `none` clears | backup | telegram_archive/config.py:1674-1695 | env reference | PACKED, PERCHAT, CONFLICT |
| THUMBNAIL_CACHE_DIR | path | `BACKUP_PATH/media/.thumbs` if writable, else `/tmp/telegram-archive-thumbs` | viewer | telegram_archive/web/thumbnails.py:129 | env reference | CONFLICT |
| TRANSCRIPTION_API_KEY | str | empty | backup | telegram_archive/config.py:1141 | env reference | SECRET, CONFLICT |
| TRANSCRIPTION_ASK_MAX_OPEN | int | `50` | viewer | telegram_archive/config.py:1187 | env reference | CONFLICT |
| TRANSCRIPTION_ASK_RATE_LIMIT | int | `30` | viewer | telegram_archive/config.py:1186 | env reference | CONFLICT |
| TRANSCRIPTION_BACKFILL_PER_RUN | int | `50` | backup | telegram_archive/config.py:1182 | env reference | CONFLICT |
| TRANSCRIPTION_CALLBACK_URL | str | empty, poll only | backup | telegram_archive/config.py:1159 | env reference | CONFLICT |
| TRANSCRIPTION_DIARIZE | bool | `false` | backup | telegram_archive/config.py:1158 | env reference | CONFLICT |
| TRANSCRIPTION_DRAIN_INTERVAL_MINUTES | int | `15` | backup | telegram_archive/config.py:1184 | env reference | CONFLICT |
| TRANSCRIPTION_ENABLED | bool | `true` | both | telegram_archive/config.py:1139 | env reference | — |
| TRANSCRIPTION_HOTWORDS | CSV list | empty | backup | telegram_archive/config.py:1150 | env reference | PACKED, CONFLICT |
| TRANSCRIPTION_LANGUAGE | str | empty, the server detects it | backup | telegram_archive/config.py:1156 | env reference | CONFLICT |
| TRANSCRIPTION_MAX_SECONDS | int | `1800` | backup | telegram_archive/config.py:1178 | env reference | CONFLICT |
| TRANSCRIPTION_MAX_UPLOAD_MB | int | `500`; `25` when unset and the provider is `openai` | backup | telegram_archive/config.py:1179 | env reference | CONFLICT |
| TRANSCRIPTION_MODEL | str | empty, the provider's default | backup | telegram_archive/config.py:1146 | env reference | CONFLICT |
| TRANSCRIPTION_PRESET | str | `auto` | backup | telegram_archive/config.py:1142 | env reference | CONFLICT |
| TRANSCRIPTION_PRIORITY_CHAT_IDS | CSV list | empty | backup | telegram_archive/config.py:1189 | env reference | PACKED, PERCHAT, CONFLICT |
| TRANSCRIPTION_PROVIDER | str | `auto` | backup | telegram_archive/config.py:1143 | env reference | CONFLICT |
| TRANSCRIPTION_TYPES | CSV list | `voice` | backup | telegram_archive/config.py:1604 | env reference | PACKED, CONFLICT |
| TRANSCRIPTION_URL | str | empty | both | telegram_archive/config.py:1140 | env reference | CONFLICT |
| TRANSCRIPTION_WEBHOOK_SECRET | str | empty | viewer | telegram_archive/config.py:1160 | env reference | SECRET, CONFLICT |
| TRUST_PROXY_HEADERS | bool | `false` | viewer | telegram_archive/web/main.py:838 | env reference | CONFLICT |
| TZ | timezone | `UTC` in the images | backup scheduler / OS runtime | telegram_archive/scheduler.py:261-270 (CronTrigger local timezone); no direct os.getenv read | env reference | CONFLICT |
| VAPID_CONTACT | str | `mailto:admin@example.com` | viewer | telegram_archive/config.py:1283 | env reference | CONFLICT |
| VAPID_PRIVATE_KEY | str | empty, generated and stored in the database | viewer | telegram_archive/config.py:1281 | env reference | SECRET, CONFLICT |
| VAPID_PUBLIC_KEY | str | empty, generated and stored in the database | viewer | telegram_archive/config.py:1282 | env reference | CONFLICT |
| VERIFY_MEDIA | bool | `false` | backup | telegram_archive/config.py:1023 | env reference | — |
| VIEWER_CHAT_BACKGROUND | str | empty, the theme's own wallpaper | viewer | telegram_archive/web/main.py:823 | env reference | — |
| VIEWER_DEFAULT_THEME | str | empty, Match system | viewer | telegram_archive/web/main.py:822 | env reference | — |
| VIEWER_HOST | str | `localhost`; compose destination `telegram-viewer`, bind `0.0.0.0` | both | telegram_archive/realtime.py:245 | env reference | CONFLICT |
| VIEWER_PASSWORD | str | empty | viewer | telegram_archive/web/main.py:835 | env reference | SECRET, CONFLICT |
| VIEWER_PORT | int | `8080`; compose destination and bind `8000` | both | telegram_archive/realtime.py:246 | env reference | CONFLICT |
| VIEWER_TIMEZONE | str | `Europe/Madrid` | viewer | telegram_archive/config.py:1261 | env reference | — |
| VIEWER_USERNAME | str | empty | viewer | telegram_archive/web/main.py:834 | env reference | CONFLICT |
| WHITELIST_RESOLVE_DIALOG_LIMIT | int | `1000` | backup | telegram_archive/config.py:858 | env reference | — |
| YOUTUBE_VIDEOS_DELETE_EXISTING | bool | `false` | backup | telegram_archive/config.py:945 | env reference | CONFLICT |
