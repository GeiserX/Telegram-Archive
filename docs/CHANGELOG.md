# Changelog

All notable changes to this project are documented here.

See [Upgrading](operations/upgrading.md) for the steps for each release.

## [Unreleased]

## [10.0.1] - 2026-12-26

This release corrects faults of 10.0.0. From 10.0.0, change the image tags or upgrade the package. There is no database migration and no new setting. From 9.x, follow [Upgrading to 10.0](operations/upgrading.md#upgrading-to-100).

**The Docker tag `latest` moves from 9.x to 10.x with this release.** If your containers use `latest`, their next update installs 10.x, so read [Upgrading to 10.0](operations/upgrading.md#upgrading-to-100) first. To stay on 9.x, set the tag of both images to `9`: `drumsergio/telegram-archive:9` and `drumsergio/telegram-archive-viewer:9`. (#1159)

### Added

- Each GitHub Release now has the program as a download for Linux, macOS and Windows, with `checksums.txt`. No Docker or Python is needed. Keep the `_bin` and `web` folders of the archive together. (#1130)

### Changed

- Event webhooks now carry `sender_id` and `sender_name` for your own messages in private chats. 10.0.0 already did this, but its notes did not say so: in 9.x both were empty. When you edit an own message that 9.x archived, the event carries the id and an empty name. (#1135)
- The documentation now covers a move from SQLite to PostgreSQL on 10.0, the supported versions, how to build and test the Rust program, and every parameter of the HTTP API. (#1135)
- The main branch no longer holds the Python program of 9.x and its tests. They continue on the `release/9.x` branch.

### Fixed

- `pip install telegram-archive` and `pip install archive-tg` did not offer 10.0.0, and now they offer this release. The Windows wheel held its web files and license with Windows line endings, so the release check refused it and nothing was published to PyPI. Every wheel now holds the same text files, whatever system builds it. (#1132)
- The listener no longer misses a message that arrives while it starts, in a channel or supergroup that is not in its chat list yet. In 10.0.0 such a message could be missing until the next backup, and its event webhook never fired. One case is left: when Telegram's answer to the listener's first request already holds a newer message of that channel, the earlier one still comes with the next backup (#1123, #1132)
- After a crash during the first start of a login, the listener starts each channel at its newest message in the chat list. 10.0.0 could ask Telegram for the whole history of every channel instead. Telegram refuses that for a busy channel, so its new messages were missing until the next backup and their event webhooks never fired (#1123, #1132)
- **A file that the browser cannot preview keeps its download.** In 10.0.0, an SVG or HEIC picture sent as a file showed "missing from the archive disk" and no download, although the file was in the archive. A photo, GIF, round video or sticker showed the same text when the server was busy or the network was down. Now the viewer asks the server once after a preview fails. It says "missing" only when the server does not have the file. In every other case the message shows the file name, its size and the download, if the login may download. A picture in an album keeps its tile, which opens the media viewer with the download. (#1135)
- **Signed-in pages no longer wait 5 seconds for a busy PostgreSQL.** In 10.0.0, each request of a signed-in page waited up to 5 seconds when PostgreSQL did not answer, for example while another program locked the login tables. The waiting requests also held database connections until the lock ended, so other pages waited longer. Now a session that the viewer confirmed in the last 29 seconds waits at most 0.2 seconds and then goes on. This also changes one limit: when PostgreSQL needs longer than those 0.2 seconds to answer, a session or a permission that another viewer ended or changed can go on for up to 30 seconds after it was last confirmed. In 10.0.0 that needed 5 seconds without an answer. A session ended in the same viewer is still refused, and a session that the viewer does not know still gets 503 until PostgreSQL answers. SQLite archives do not change. (#1125, #1132)
- On PostgreSQL, a search across all chats finds a rare or missing word fast again for a login or share link limited to 100 chats or fewer. In 10.0.0 it looked up the transcript of every media file in those chats, which took 0.1 to 0.2 seconds for several chats with up to 10,000 media files and up to about a second for one chat with more than 100,000. The viewer now checks first how common the word is, and finds a rare word through the text index. Common words take as long as before. (#1132)
- `export -o` works again for a mounted file in a folder without free space. In 10.0.0 it stopped with `No space left on device`. A mounted file now takes the export itself, as in 9.16.2. (#1132)
- `export -o` and `export-chat --force` keep the owner of the file they replace, where the system allows it. In 10.0.0, an export by root gave a private file (mode `0600`) to root, and its owner could no longer read it. Where the owner or the group cannot be kept, `export` writes into the old file if it may. (#1132)
- **A media folder that the program cannot write now has its name in the log.** In 10.0.0 the backup, the listener and gap fill said only `I/O error (PermissionDenied)`. The line now names the folder and the user ID that must be able to write there. It never shows a file name or a chat ID. (#1135)
- **`migrate` says which right a PostgreSQL role lacks.** In 10.0.0 it called the archive read-only when the role did not own the table `media_transcripts`. The warning now names the table and the `GRANT CREATE ON SCHEMA` and `ALTER TABLE ... OWNER TO` commands that help, in the order that PostgreSQL needs. The error about `chat_folders` names both tables, so one round of changes is enough. (#1135)
- **The settings file option works before every viewer command.** The viewer image refused `archive-tg --env-file PATH viewer config check`, `--help` and `-h` with `Unsupported viewer command.` in 10.0.0. Now they run, and so does `--env-file=PATH`. Backup commands are still refused. (#1135)
- **The settings check of the viewer no longer asks you to start a backup that already runs.** On PostgreSQL, `config check` in 10.0.0 always warned that the backup database settings could not be verified. When the backup recorded the same host, port, database and schema revision, the check now says that they match and that it does not connect to PostgreSQL. A missing archive folder or a different database still gives a warning. (#1135)
- No warning about incomplete single sign-on when only the optional `OIDC_*` settings have a value. The Compose file of 9.x always sets three of them, so 10.0.0 warned people who never used single sign-on. (#1135)
- The Compose file now says that the PostgreSQL password file needs the `secrets` block at the end of the file. In 10.0.0, uncommenting every line marked for PostgreSQL gave a file that Compose refused. (#1135)
- **"End every session" always reloads the page.** In 10.0.0 the sign-in page appeared without the reload when no chat was open. Now the page reloads in both cases. (#1135)
- The viewer clears the sign-in inputs after sign-in and when a session ends. A failed sign-in still keeps the username. (#1135)
- Every link in the release notes now opens the right page. (#1130)

## [10.0.0] - 2026-12-25

[Upgrade to 10.0](operations/upgrading.md#upgrading-to-100)

Archive-TG runs the backup and viewer as one native program. The Docker images keep their names, `drumsergio/telegram-archive` and `drumsergio/telegram-archive-viewer`. SQLite and PostgreSQL stay at archive revision 044.

**Unraid:** to stay on 9.x, open Docker, click the container, choose Edit and set Repository to `:9` for the archiver and every viewer. To move to 10.0, set `:10`.

**Image tags:** `latest` stays on 9.x at first and moves to 10.x in a later step. To get 10.0, use the `10` or `10.0.0` tag.

The Community Applications templates now pin `:9`, but Unraid keeps each installed container's saved template, so that change only affects new installs. See [Unraid](operations/upgrading.md#unraid-100).

### Changed

- Pin both images to `:9` until you are ready. Back up the archive and stop 9.x by hand. The first 10.0 backup imports existing Telegram logins automatically. Keep `./data/session` and skip `auth`. While it runs, 10.0 locks its own session store in the folder `SESSION_DIR/<name>/`, where the name is `SESSION_NAME` without a `.session` ending. It takes the 9.x lock file `.tg-archive.lock` only while it imports a 9.x login. If the file system cannot lock files, 10.0 prints a warning and runs without the lock. An empty `SESSION_NAME`, one that ends in `/`, or one whose last part is only `.` or `..` now stops the start. See [how to rename that login](operations/upgrading.md#authorize-100).
- Upgrade all viewers together. [Rolling back](operations/upgrading.md#rollback-100) with a database that 10.0 wrote signs everyone out of the viewer.
- Run `archive-tg config check` before starting either service. Use `config migrate` to preview the shared and backup-only environment files. The 9.x command aliases and renamed settings print a notice until v11.
- The viewer returns UTC timestamps and JSON booleans (`edit_hide` stays `0`, `1` or `null` on message routes and is a boolean in the `/ws/updates` `edit` frame). Update API clients before switching the server.
- `POST /api/push/subscribe` now refuses subscription keys that cannot encrypt with HTTP 400 `Invalid subscription keys`. Scripts that previously sent placeholder keys must send real browser keys.
- Requests to an event webhook, a transcription server, a single sign-on provider or a push service carry `User-Agent: Archive-TG/<version>`. 9.x sent the name of its Python library, so change any firewall rule that allows only that name.
- The PyPI package `telegram-archive` now holds the native CLI and viewer, with both command names. Upgrade it in place. The new package `archive-tg` has no files of its own and installs the same version of `telegram-archive`. Applications that import the old Python classes or supply a Telethon client must stay on 9.x or call the CLI.
- The first backup start builds new indexes, which can take several minutes on a large archive. The log shows `Building index` for a large table. If the start is interrupted, the next one builds them again.
- The first viewer start clears every stored push subscription, and so does a start after a stop that was not clean. Each browser subscribes again the next time it opens the viewer.
- 9.x and 10.0 cannot resume each other's JSON imports. Finish an interrupted import with the version that started it, or run the same command with `--merge`.
- The storage size in the statistics can change. It now includes chat folders in the media folder that are links to a folder elsewhere. On Linux and macOS, a file with several hard links counts once.

### Fixed

- The listener now applies edits and deletions made in private chats and basic groups while it was disconnected. 9.x lost them. Deletions still need `LISTEN_DELETIONS=true`.
- When the database is away, the listener tries a live update again for about 25 seconds. 9.x left the update out after about 3 seconds, and at once for some errors.
- `SYNC_DELETIONS_EDITS` no longer marks messages as deleted when a group or channel only hides them from the account. With `DELETION_MODE=hard`, 9.x removed such messages from the archive.
- When Telegram sends only part of a person's details, the stored last name, username and phone stay. 9.x cleared them.
- An HTML import from Telegram Desktop 5 keeps attachments, the text of forwarded messages, polls, places and contacts. It reads one page at a time, goes on after a missing page and warns about it. 9.x stopped at the first missing page without a warning.
- On PostgreSQL, each migration moves id counters that are behind their table. If the role may not change a counter, the log has a warning to act on. After a move from SQLite, new accounts, share links, audit entries and push subscriptions could fail with a duplicate key error.

## [9.16.2] - 2026-12-22

A backup to PostgreSQL no longer stops at a single message it cannot store. No database migration is needed.

### Fixed

- **One message no longer holds up a chat.** Text and numbers from Telegram are now fitted to the database before they are saved, in backups, live capture, gap filling and imports. If the database still refuses a message, only that message is left out. The log then shows its number and the kind of error, and never its text.
- **A chat that had stopped catches up by itself.** The next backup goes on where the chat stopped. A message that an older version had already passed over stays missing. To look for it, run `fill-gaps -t 1` for that chat, which can take long in a chat with many deleted messages.
- **Moving an archive from SQLite to PostgreSQL, and `merge`, copy every row.** Before, one value that only SQLite accepts could stop the copy.
- **A very long imported text is stored on PostgreSQL.** When it is too long for the search index, its first 100,000 characters are kept and the log says so.
- **Error lines about a refused value show the kind of error only.** They could quote a part of the message before.
- No migration, no new setting and no new dependency. SQLite archives store what they stored before.

## [9.16.1] - 2026-12-22

### Security

- **Sender details follow the account.** In an archive with several accounts, a login limited to some accounts or chats, and a share link, now see a sender's name, username, "deleted account" date and photo only as the message's own account stored them. The name stored with the message comes first, then the private chat that account has with the sender. A sender it stored nothing about shows as `User <id>` in the viewer and "Unknown" in an export, with initials in place of a photo. This covers the chat, the search inside a chat, the jump to a date, the pinned list, reply quotes, the media gallery, the chat list, both exports, push notifications and every photo link.
- **Names written by a backup follow the account too.** "Forwarded from X" and "X was added to the group" use a name the backing-up account knows, with no extra request to Telegram. If it knows none, the forward has no name and the line says "Someone". Lines stored earlier keep their text, because the archive did not record where their names came from.
- A photo that can differ between logins is now confirmed only by its ETag, never by its date.
- Logins without a limit, and archives with one account, see exactly what they saw before.
- **The logs no longer show parts of the database password.** When the password in `DATABASE_URL` holds a character that must be percent-encoded, such as `/`, `?`, `#` or `@`, a part of it can be read as the host, the port or the database name. The container start, the viewer's live updates, the database health check, `migrate`, `scripts/migrate-sqlite-to-postgres.py` and `scripts/migrate_media_paths.py` could then print that part in an error. They now print the kind of error and what to do: percent-encode the password, or use the `POSTGRES_*` settings. When the address is clear, the reason still shows, for example a wrong password or a refused connection.
- An `EVENT_WEBHOOK_URL` that cannot be read now switches the webhook off with a warning. Before, the start stopped with an error that could quote the user name and password in it.
- No migration, no new setting and no new dependency. Some older messages can lose a name for limited logins, because versions before 7.28 stored no name with the message.

### Changed

- **The start line can leave out the server.** With an unencoded `@` in the password of `DATABASE_URL`, the container still connects as before. Its log now says "Connecting to PostgreSQL at the server in DATABASE_URL..." and does not name the host and port. Percent-encode the `@` as `%40` to see them again.

## [9.16.0] - 2026-12-22

An automation can start when a message arrives: the event webhook can now fire for new messages. No database migration is needed.

### Added
- **The event webhook can fire for new messages.** Add `message_new` to `EVENT_WEBHOOK_EVENTS`, and it fires when the listener archives a new message. It is off by default: a webhook that names no events still fires only for edits and deletions. The list replaces the default, so name every event you want. Delivery is best effort (3 attempts, no redelivery), and messages that only the scheduled backup stored do not fire it. See [Act on new messages in one chat](configuration/event-webhook.md#act-on-new-messages-in-one-chat). (#1040)
- **Webhook bodies can tell your own messages apart.** The new `{is_outgoing}` placeholder is `1` for a message the archive's own account sent and `0` otherwise, for all three events. (#1040)

### Changed
- **The default webhook body has one new field.** It carries `is_outgoing` as a number. (#1040)
- Update FastAPI, qrcode, ruff and Uvicorn. (#1019)

## [9.15.1] - 2026-12-19

A message from an anonymous group admin shows the group as its sender, not "Deleted Account". Shared links and jumps in the viewer no longer act on a view the reader has left. No database migration is needed.

### Fixed
- **An anonymous admin's message shows the group as its sender.** Telegram sends such a message without a sender, and the archive used to store none, so the viewer called it "Deleted Account". The backup and the listener now store the group's id and title as the sender, with no extra request to Telegram. The listener now also keeps the admin's signature, as the backup already did. For messages archived before this release, the viewer names the group. The message shows the group's picture beside it when the archive has that picture. A message with no sender outside a group now reads "Unknown", and "Deleted Account" now needs a recorded deletion. Thanks to @vebocharov for the report and @ashishdhillon for the first fix. (#862, #863)
- **A shared link no longer overrides the view the reader picked.** The Back guard is armed as soon as a shared link shows its chat or topic list, so the first Back closes it. The viewer takes the link out of the address bar as the page loads, so a reload never reopens a link that opened or that the reader left. Signing out drops a link the tab still holds. Closing a chat discards its in-flight loads, so a late page no longer shows an error toast on a closed chat. (#726)
- **Jumps stop once the reader changes the view.** A shared link, a notification, a tag result, a search hit, a pasted t.me link, a forwarded message's origin, a date pick and the playbar each stop after any wait once the reader moves on. They no longer open a chat, scroll, outline a message or show a toast for a view the reader left. Typing in the chat search counts as a change at the first key. A jump made while a chat search, a deleted-only or an edited-only search waits out its 300 ms pause drops that search. A message page that fails after the reader changed the view no longer shows a "Failed to load messages" toast. (#726, #729)
- **In-chat jumps and pane loaders respect the reader's view.** A jump inside the open chat (a reply, or "Show in chat" from the gallery, the lightbox or a deleted or edited row) counts as a view change. Picking a chat or topic, clearing a search, going back to the newest messages and a viewer switch no longer scroll the pane to the bottom after the reader has jumped, searched or picked a date while they load. Tags, hit-list rows and Show as Chat no longer search or move the hit counter after the reader has moved on. (#729)
- Fix the Spanish thousands separator in the search truncation text. (#726)

## [9.15.0] - 2026-12-17

The viewer comes in Arabic, laid out right to left, and can hide service events or messages that wait for a download. Only one process can use a Telegram session folder at a time. No database migration is needed.

### Added
- **The viewer speaks Arabic.** The **Language** picker lists Arabic, and a browser set to Arabic picks it on the first visit. Arabic lays the whole interface out right to left. The chat list moves to the right and the info panel to the left. Bubbles, their tails and the back arrows mirror with them. The pane resize handles sit on each pane's inner edge, and the arrow keys follow the mirrored sides. Telegram IDs and usernames keep their left-to-right order inside the Arabic layout. Counts use the singular noun after the number, because the viewer has only two plural forms so far. Thanks to @A-AL-ANAZI. (#708)
- **Filter the chat timeline.** The main menu has **Hide messages with pending media** and **Hide service messages**. Both switches start off, and each browser remembers its own choice. They apply to the timeline and to searches inside a chat. A direct link can still open a hidden message. Global search, exports, folder membership and the backup keep every message. Hiding service events needs SQLite or PostgreSQL 16 or later. See [Filter the chat timeline](viewer/using-the-viewer.md#filter-the-chat-timeline).
- **Image tags for a release line.** Stable releases also publish major and minor image tags, such as `9` and `9.15`, so you can stay on one release line. `latest` follows stable releases of the backup and the viewer. Use `edge` to try changes on `main`. See [Image tags](operations/upgrading.md#image-tags).

### Changed
- **Only one process uses a session folder at a time.** `schedule`, `backup`, `fill-gaps`, `backfill-topics`, `reclassify-round-videos`, `backfill-details`, `auth`, `python -m telegram_archive.listener`, `scripts/auth_noninteractive.py` and `scripts/restore_chat.py` take an OS lock on `.tg-archive.lock` in the folder that holds the `.session` file and keep it until they exit. That is the real folder after symlinks, so two paths to one folder share one lock. `connect()` takes the lock before it restores or snapshots the session file, so a refused process changes no file. So does `run_backup()` in the Python API. With one account, it raises `SessionLockHeld`. With several accounts, it logs the refused account and goes on to the next one. The call then returns normally if another account succeeds, and raises `RuntimeError` if every account fails, so a caller cannot catch `SessionLockHeld` to detect a partial backup. **Behaviour change:** before, a second process on the same session started and could make Telegram invalidate the login. Now it stops at start with an error that says to stop the other process first, for example with `docker compose stop telegram-backup`. The lock ends with its process, even after a crash. On a filesystem that cannot lock files, the app logs one warning and runs without the lock, and it tries again each time it next takes the lock. Any other lock file error, such as missing permissions, stops the start. (#716)
- **Sign everyone out of the viewer before a rollback.** `scripts/rollback-viewer.sh --revoke-all` signs every viewer user out. It checks that all viewer sessions are gone and that share links are unchanged, and only then starts the restored viewer. A viewer built from this release refuses to start when the database holds session rows in a format it does not know.

### Fixed
- **The session backup copies no longer lose a write.** The `.session.bak` and `.session.authenticated` copies of the Telegram session now go through SQLite's backup API instead of a plain file copy. A plain copy missed changes that were still in the `-wal` file. It also let another program that opened and closed the session file at the same moment remove `-wal`. If the backup was then killed, the next session write of a running backup could be lost. A session path through a symlink and `..` now copies the file the system opens, not the one the path text points to. A backup path that is the live session itself, for example through a symlink, now raises `shutil.SameFileError` as the old copy did. It no longer replaces the session under the running client. A copy that cannot get a read lock on the live session within 30 seconds now fails with an error instead of waiting for ever. The copies run outside the event loop, so that wait does not pause the listener or the other accounts. (#715)
- **Reaction snapshots keep their order.** A message's reactions are dated by when the archive received them from Telegram, not by when the row was written. The newest snapshot wins, even when a slow media download or gap filling writes an older one later, and whether the backup or the listener saw it.
- The standalone listener's start banner says it holds the session lock and points at `schedule`.

## [9.14.2] - 2026-12-11

The demo archive looks like a real one: real-looking videos, sticker emoji, and a full location and poll. No database migration is needed.

### Changed
- **The demo archive looks like a real one.** The demo generator's round video shows snow falling on hills, and its video and GIF pan across a drawn landscape, in place of colour gradients and test patterns. Every sticker carries its emoji, as Telegram sends it. The private chat's oldest location and poll now hold a point and a question with votes, in place of the "details not archived" state, so nothing in the demo looks broken. (#674)

## [9.14.1] - 2026-12-08

In whitelist mode, a `CHAT_IDS` entry with the wrong peer prefix no longer makes the backup scan every dialog again on each restart. No database migration is needed.

### Fixed
- **Whitelist mode stops re-scanning dialogs on every restart.** The backup now corrects a chat ID with the wrong peer prefix when exactly one archived chat matches it. Examples are a user ID with a `-` or `-100` prefix, or a group or channel with the wrong prefix. If a negative ID has no exact match in the cache, the whitelist lookup tries the other peer forms in the Telethon session. It uses a result only when the result is unambiguous. The bounded dialog scan matches unique bare peer IDs. After the scan, the backup tries to save the Telethon session, so the access hashes it learned can survive a restart. After a completed scan, a `CHAT_IDS` entry that stays unresolvable is still saved and skipped on later runs. An unresolvable followed-migration ID is never saved, so it can still start a scan on the next run. A first-pass miss that the fallback resolves now logs at `DEBUG` in place of `WARNING`. The summary warning still logs for a chat that stays unresolvable, and when the dialog scan is off. (#672)

### Changed
- The README, the docs site and the viewer's Tools & discounts page list Unraid. The README and the docs site also link to [Run on Unraid](getting-started/unraid.md). (#671)

## [9.14.0] - 2026-12-08

The viewer interface now comes in Spanish, Simplified Chinese and Traditional Chinese, and video thumbnails come from Telegram itself when it has one. No database migration is needed.

### Added
- **The viewer speaks your language.** The main menu has a **Language** picker with reviewed Spanish, Simplified Chinese and Traditional Chinese. The first visit follows the browser's language, the choice is remembered, and **System language** goes back to the browser default. Dates and counts follow the language. English fills in any missing entry. The archive itself is never translated: messages, transcripts, chat and folder names, sender names, file names and search snippets stay as stored. A follow-up moved the remaining interface words through the dictionaries: search badges, folder counts, What changed cards, empty notes, errors, sign-in errors, admin summaries, confirm dialogs and screen reader text. Thanks to @alkaid-ops. (#663, #669)
- **Tools & discounts.** The menu footer opens a page with tools that help someone who runs the archive (off-site storage, a VPS, a managed host), with their discounts, and the direct support links. The README and the docs site have the same section. (#666)

### Changed
- **One 320 px thumbnail size for photos and videos.** After a video download, the backup and listener store Telegram's own thumbnail and fall back to an `ffmpeg` frame. When a 320 px still is missing, the viewer writes a 320 px copy of a cached 400 px still whose file name is unambiguous and keeps the 400 px file. HTML exports reuse the stills, and the old `/media/thumb/200` and `/400` URLs stay as aliases. Thanks to @alkaid-ops. (#659)
- The docs site counts visits with a self-hosted Umami instance that sets no cookies. (#660)
- The README shows the OwnDataClub member badge. (#662)
- Updated dependencies: filelock 4.3.0, fastapi 0.165.1, uvicorn 0.55.0 and zensical 0.1.5. (#664, #667)

## [9.13.0] - 2026-12-04

Search now shows how many messages match and lets you step through them or open a results list. The viewer also gains a message menu, a tablet layout, and picture zoom. No database migration is needed.

### Added
- **A message menu, a tablet layout and picture zoom.** Right-click a message, or long-press it on a phone, for its actions: copy the text or a link, open or download the media, go to the reply or the forward's original chat, the edit history, the sender and the message info. A phone shows the same list as a bottom sheet. Links, pictures, players and selected text keep the browser's own menu, and <kbd>Shift</kbd>+right-click always opens it. From 768 to 1023 px the info panel opens over the chat instead of as a third column. Pictures in the lightbox zoom with the buttons, the wheel, a double-click, a pinch or <kbd>+</kbd> <kbd>-</kbd> <kbd>0</kbd>, and a zoomed picture pans up to its edges. With a chat open, <kbd>Ctrl</kbd>/<kbd>Cmd</kbd>+<kbd>F</kbd> opens the search in the chat, and <kbd>Alt</kbd>+<kbd>Up</kbd> or <kbd>Down</kbd> opens the previous or next chat. Thanks to @alkaid-ops. (#655)
- **Search shows the total and lets you step through matches.** Use the up and down arrows beside the “N of M” counter, or open **Show as List** and choose a result. Hashtags can search **This Chat**, **My Messages**, or **All Chats**. The viewer shows a `+` when the count is capped. `GET /api/chats/{ref}/messages/search-count` returns the in-chat count using the same filters as the results. Global and tag searches return `total` and `total_capped` on the first page. Thanks to @alkaid-ops. (#656)

### Changed
- Updated four GitHub Actions dependencies: CodeQL 4.39.5, docker/login-action 4.8.0, setup-uv 10.4.0, and action-gh-release 3.0.4. (#654)

### Fixed
- **The Archived Chats count refreshes as you use the viewer.** The row updates when All Chats reloads, and the archived list reports its own total. A search containing only spaces now lets the chat list load more pages. (#658, #652)

## [9.12.0] - 2026-12-01

On a phone, Back now closes the open view instead of leaving the archive, and a viewer limited to archived chats can reach them again. No migration. Docker deployments only need the new pins.

### Added
- **Back closes the open view instead of leaving the viewer.** A phone's Back button, or the browser's, closes the view on top, one at a time. The order is a dialog, a photo, a menu, the gallery, the info panel, a search in the chat, the pinned messages, What changed, a topic, the chat, the topic list, then a search of the chat list. A chat opened from search results closes back to the results, and the next Back clears the search. A topic closes back to its forum's topic list, and the next Back shows the chat list. With nothing open, Back leaves the viewer as before. The viewer keeps one history entry while a view is open, so the browser history does not grow by one entry per view. The chat header's back arrow closes the gallery with the chat, and in a forum topic it returns to the topic list. A video in the photo viewer plays inline on a phone. Before, a phone could play it full screen, and the first Back then only left full screen. The manifest now names `/` as its `id` and `scope`. Thanks to @alkaid-ops. (#650)

### Fixed
- **The Archived Chats row shows when the main list is empty.** A viewer login allowed only archived chats saw "No chats yet" and had no way to reach its chats except search. The row and the empty note now share one rule, so the row shows whenever archived chats exist in the All Chats view. Thanks to @alkaid-ops. (#649)

## [9.11.0] - 2026-11-26

A shared message link now opens on its message, centered and outlined, after any kind of sign-in. No migration. Docker deployments only need the new pins.

### Added
- **A shared message link opens on its message.** A `/?chat=<ref>&msg=<id>` link, from **Copy link** or a push notification, now opens its chat and lands on the message, centered and outlined, even far back in history, in a forum topic, inside an album or on a folded deleted message. It works when the reader is already signed in, after a password or share-token sign-in and after single sign-on; before, a sign-in lost the link. The app stays usable while the link loads, and the message stays centered while pictures above it load, until the reader scrolls, taps or types. Thanks to @skywinder. (#645)

### Changed
- **Every jump outlines its target the same way.** A reply quote, a search hit, the gallery, a date jump and a shared link all outline the message they land on, and a jump to one picture of an album outlines that picture. (#645)

### Fixed
- **A link that cannot open says so once.** A link to a message the archive does not have shows "Linked message unavailable" once and leaves the address bar. A link with a malformed message id opens the chat at its newest messages. A network or server error keeps the link, so a refresh can retry it. If the reader opens another chat, a topic or goes back to the chat list while a link loads, the link stops and leaves the address bar. (#645)
- **The sign-in form no longer shows before the session check ends.** The viewer shows "Loading archive…" during the first session check instead of the sign-in form, and a wrong password keeps the form on screen with the cursor in the password field. (#645)

## [9.10.0] - 2026-11-24

Older messages can now be re-checked for edits and deletions a slice per run, so a large archive no longer needs one very long full run. Migration 044 runs on start. Docker deployments only need the new pins.

### Added
- **Older messages can be re-checked a slice per run.** With `SYNC_DELETIONS_EDITS_DAYS` above 0, edits and deletions of older posts were caught only by a run with `SYNC_DELETIONS_EDITS_DAYS=0`. On a large archive that one run takes many hours, mostly waiting on Telegram's rate limit, and it grows with every chat. `SYNC_DELETIONS_EDITS_OLDER_PER_RUN=N` also re-checks up to N messages older than the window on each run, for each account, shared by its chats. Each request to Telegram counts as 100 of them, so a run makes at most N / 100 requests, rounded up. The chats whose last full check is oldest go first, and a large chat continues on the next run from the message where it stopped. When a chat's check reaches its oldest message, the time is recorded and the chat goes to the back of the line. A request that fails with an error other than a FloodWait is skipped and tried again on the chat's next check. So every archived message is re-checked over several runs, without one very long run and without changing `CHAT_IDS`. Telegram takes about 100 seconds per 1000 messages. The default, `0`, changes nothing. Migration 044 adds the progress to `sync_status`. See [Re-checking older messages over several runs](configuration/schedule.md#sync-rotation). Thanks to @Scalpinho for #641.

## [9.9.0] - 2026-11-23

A contact who deletes their Telegram account keeps the name the archive had, the viewer marks that account as deleted, and chat search finds a full name or an `@handle`. Migration 043 runs on start. Docker deployments only need the new pins.

### Fixed
- **A deleted Telegram account keeps its archived name.** When a contact deleted their account, the next backup or listener update sent it with no first name, last name or username. That snapshot erased the names the archive had. The private chat lost its name and dropped out of chat search. The archive now keeps the names, username and phone it had. Chat search also matches the full "first last" name and a username typed with a leading `@`. Thanks to @skywinder. (#636)
- **The archive records that an account was deleted, and the viewer shows it.** Since #636 a deleted contact kept its name, but it looked like a live contact. Migration 043 adds `account_deleted_at` to chats and users: the time the archive first saw Telegram report the account deleted. It is set once and never cleared. The viewer shows the kept name with a "Deleted account" tag in the chat list and in message search, and "deleted account" in the chat header. A sender in a group gets the same tag once the archive has seen that account deleted, for example through a private chat with it. A deleted account sends no new messages, so a group member the archive sees only in that group stays untagged. A chat whose names an older snapshot already erased still reads as a deleted account. The API carries the field on chats as `account_deleted_at` and on messages as `sender_account_deleted_at`. It is `null` for a live account. See [Deleted accounts](reference/api.md#deleted-accounts). (#637)
- **An import no longer writes the export's display name over the names the archive captured.** `telegram-archive import` wrote each sender's display name into the user's first name, or an empty string for a deleted account. It also wrote the chat's export name into a private chat's first name, and a blank export title over a group's title. A person's name is now filled only when the archive has none. A group or channel still takes the export's title, unless that title is blank. (#637)

## [9.8.0] - 2026-11-12

A chat can be exported from the command line, and the project has a new logo. No migration. Docker deployments only need the new pins.

### Added
- **Export a chat from the command line, as JSON or as the HTML ZIP, without the web viewer.** `telegram-archive export-chat --chat <id, ref or @username>` writes the same file the viewer's **Export chat** downloads: the JSON byte for byte, or the ZIP of pages that open offline, with the same `--media`, `--max-file-mb`, `--no-players`, `--from`, `--to` and `--changed-since` options and the same limits. It reads media from the archive's media folder, so a pip install or the backup container alone can export. It never replaces an existing file unless given `--force`. See [export-chat](reference/cli.md#export-chat). (#627)

### Changed
- **A new logo, without the paper plane.** The mark is now an open ring that runs back, around two message rows, in teal. It replaces the logo, the favicon, the banner and the icons the viewer shows when it is installed as an app. The favicon holds 16, 32, 48 and 256 px pictures; it held one before. The paper plane is Telegram's mark, and this project is independent of Telegram. A browser that installed the viewer as an app keeps the old icon until it reads the manifest again. The viewer's themes do not change. (#629)

## [9.7.0] - 2026-11-07

Chats can now be exported as HTML pages that open offline, with photos, voice and video playable inside them, and the listener catches up on busy channels right after a restart instead of 15 minutes later. No migration. Docker deployments only need the new pins.

### Added
- **Export a chat as an HTML page that opens offline, with photos, voice and video playable inside it.** **Export chat** has a new format, **HTML page (opens offline)**, and `GET /api/chats/{chat_ref}/export` takes `format=html`. It downloads a ZIP laid out like a Telegram Desktop export: `index.html`, paged `messages.html` files, one stylesheet and a folder per media type. You pick which media types to copy (in the dialog, all but files start ticked; through the API, only the types named in `media=`), a size limit per file (50 MB by default) and whether media plays in the page or shows as a link card. A file left out keeps its card and says why. The pages need no server, no network and no JavaScript. Deleted messages, earlier versions, reactions and transcripts are kept, as in the viewer. JSON stays the default and its output does not change; a JSON request that sends `media`, `max_file_mb` or `players` now gets a 400 instead of having them ignored. No-download logins still cannot export. See [Export as HTML](viewer/using-the-viewer.md#export-as-html) and [HTML export](reference/api.md#html-export). Thanks to @C-Mberland for showing the need in #624. (#625)

### Fixed
- **After a restart, the listener replays each channel at once instead of 15 minutes later.** Telethon fetched a saved channel's missed updates only 15 minutes after the saved state was loaded, so a busy channel often passed the 100 updates Telegram replays for a user account and its gap was dropped as too long. The same requests now go out as soon as the saved state is loaded, for every channel the session has an access hash for; one Telegram rate-limits then is still retried 15 minutes later. The too-long warning now says what is lost: new messages still arrive with the next backup, edits and deletions in the gap come back only with `SYNC_DELETIONS_EDITS=true` within `SYNC_DELETIONS_EDITS_DAYS`, and a message posted and deleted inside the gap cannot be recovered. See [Catching up after a disconnect](configuration/listener.md#catching-up-after-a-disconnect). (#608)

### Changed
- **`LOG_CHAT_TITLES=true` also names the channel in the listener's too-long warning**, with its cleaned title and its id (`-100…`, as the archive stores it), so you can tell which channel lost its replay. Off by default, and off the line is unchanged: no title, no id. Thanks to @Scalpinho for asking. (#608)

## [9.6.0] - 2026-11-02

Edits and deletions are easier to keep up with on large archives: the listener catches up on what changed while it was stopped, and `SYNC_DELETIONS_EDITS` can check only recent messages. No migration. Docker deployments only need the new pins. Thanks to @Scalpinho, whose measurements in #608 led to both.

### Added
- **`SYNC_DELETIONS_EDITS` can check only recent messages.** Telegram answers about 300 ids per 30 seconds by id, so on an archive of millions of messages one sweep took days. `SYNC_DELETIONS_EDITS_DAYS=N` re-checks only messages posted in the last N days, highest message id first. The default, `0`, re-reads every message as before. Changes to older posts wait for a run with `0`. See [Checking only recent messages](configuration/schedule.md#sync-window). (#608)

### Fixed
- **The listener now replays edits, deletions and new messages missed while the process was stopped**, from the update state Telethon already keeps in the session file. Before, a restart started from "now" and only `SYNC_DELETIONS_EDITS` recovered what changed while it was down. Replayed deletions still need `LISTEN_DELETIONS=true` and go through the mass-operation limit. If Telethon is still fetching a difference when the listener connects, the replay waits up to 10 minutes for it to finish instead of being skipped. See [Catching up after a disconnect](configuration/listener.md#catching-up-after-a-disconnect). (#611, #614)

## [9.5.1] - 2026-11-01

A security update for one dependency, plus CI updates. No migration. Docker deployments only need the new pins.

### Security
- **pyasn1 0.6.5.** pyasn1 comes in through `rsa`, which Telethon uses. Version 0.6.4 had four decoding paths where crafted ASN.1 input took quadratic CPU time (GHSA-2qm8-x737-gmw5, GHSA-mm57-4v3p-rchx, GHSA-9m75-vc3g-4x39, GHSA-fm9c-5rcf-2q5p). (#606)

### Changed
- CI actions: setup-python 7.1.0, CodeQL 4.39.1, docker/login-action 4.7.0, setup-uv 10.3.3, gh-action-pypi-publish 1.14.3. (#604, #605)

## [9.5.0] - 2026-10-28

Better evidence of what the archive captured and what it may have missed: deletions the listener's limiter refuses are now logged and counted, the status shows when each listener last heard from Telegram, exports can pick up only what changed, and the What changed feed no longer skips rows between pages. Includes migration 042, which adds six timestamp indexes; on a large archive the first start after upgrading takes longer while PostgreSQL or SQLite builds them. Thanks to @Scalpinho, whose questions in #599 led to all of it.

### Added
- **The status shows when each listener last received an update from Telegram.** Each listener row in `telegram-archive status --json` and `GET /api/status` gains `last_update_at` (the last handled Telegram event, not the heartbeat), `deletions_blocked` (since the listener started) and `last_rate_limit_at`. They are written with the 30-second heartbeat, so there is no extra write per message. Alert on a stale `last_update_at` to catch a listener that runs but no longer receives anything. (#600)
- **Exports can take only what changed.** `telegram-archive export --changed-since <time>` and the viewer export's `changed_since` keep the messages whose archive record changed at or after that time: newly stored, seen deleted, or given a new text version, earlier media, poll or preview state or reaction state. Old messages edited or deleted after the last run are included, with their whole history. See [Exporting only what changed](reference/cli.md#export-changed-since). (#601)

### Fixed
- **Deletions the mass-operation limiter blocks are no longer silent.** Each deletion event it blocks logs one warning with the message ids and says whether `SYNC_DELETIONS_EDITS` will record them later. The per-chat "deletions discarded" figure at shutdown always read 1; it now counts every blocked deletion. (#600)
- **Paging through the What changed feed lists every change.** Rows stored at the same instant across a page boundary were skipped. `/api/changes` now returns an opaque `next_cursor` that pages losslessly; `before` and `next_before` still work for older clients. (#602)

## [9.4.2] - 2026-10-26

Live updates work again on SQLite, plus dependency updates. No migration. Docker deployments only need the new pins.

### Fixed
- **Open viewer tabs update live again on SQLite.** The backup's push to the viewer sent dates through plain `json.dumps`, which cannot write a `datetime`, so every push that carried one (new and edited messages among them) failed with "Object of type datetime is not JSON serializable" and showed only after a refresh. The push now writes dates as ISO text, the same as the PostgreSQL path. Capture was never affected. Thanks to @jcugat for the report and the fix. (#593)

### Changed
- FastAPI 0.161.1, Alembic 1.20.1, and the development tool ruff 0.17.2, which the pre-commit hook now runs too. (#595)

## [9.4.1] - 2026-10-23

Fixes from a second review of the single sign-on and QR login added in 9.4.0. No migration. Docker deployments only need the new pins. If you sign in through OpenID Connect, register the viewer's root URL as a post-logout redirect URI at your provider.

### Fixed
- **Taking someone out of `OIDC_ADMIN_USERS` now takes away their master role.** A master session kept its role after a restart, so a removed admin stayed admin until the session expired (30 days by default). A master session whose name is no longer `VIEWER_USERNAME` or in `OIDC_ADMIN_USERS` now ends on its next request. The same applies to sessions of an old `VIEWER_USERNAME` after renaming it. (#588)
- **Single sign-on works with providers that expect the client secret as HTTP Basic.** The token request sent the secret only in the form body, so Authelia, Zitadel and other providers set to `client_secret_basic` answered 401 on every login. The viewer now uses Basic unless the provider lists only `client_secret_post`, and a failed token request logs the HTTP status. (#588)
- **Signing out of a single sign-on session also signs out of the provider** when it advertises an `end_session_endpoint`. Before, on a shared browser, the next person to click single sign-on was signed straight in as the previous one. Register the viewer's root as a post-logout redirect URI at the provider. (#588)
- **Signing out after a password login no longer goes to the provider.** An SSO session that expired without a logout left a marker cookie behind, so a later password session's logout was sent to the provider's sign-out page. Password and share-link logins now clear it. (#588)
- **A single sign-on identity can no longer take a `token:` name**, the names share-link sessions use. Such a name could end a share link's sessions. (#588)
- **Single sign-on failures always return to the login page.** A database error while looking up the account, or an ID token with a huge `exp` number, answered a raw 500 with no audit entry. (#588)
- **The 2FA password is hidden on the code login too**, not only with `--qr`. (#590)
- **A scan of the last QR code is no longer reported as expired**, and each QR code stays on screen for its full 30 seconds even when the host clock is wrong. (#590)

## [9.4.0] - 2026-10-23

Two ways in that did not exist before: the viewer can sign in through your own OpenID Connect provider, and the backup can log in to Telegram with a QR code when the verification code never arrives. No migration. Docker deployments only need the new pins.

### Added
- **OpenID Connect single sign-on.** Set `OIDC_ISSUER`, `OIDC_CLIENT_ID`, `OIDC_CLIENT_SECRET` and `OIDC_REDIRECT_URI` and the login page offers a single sign-on button. See [Single sign-on with OpenID Connect](viewer/access.md#single-sign-on-with-openid-connect). Thanks to @jordanfelle. (#588)
- **Log in with a QR code when the verification code never arrives.** `telegram-archive auth --qr` shows a QR code in the terminal; scan it from a Telegram app that is already logged in (Settings > Devices > Link Desktop Device) and no code is needed. Typing `qr` at the code prompt does the same. Telegram sometimes never delivers the login code to third-party apps, and it stopped sending SMS codes to them in 2023, so this was the only way in for some accounts. Two-step verification and the phone number check work as before; the 2FA password is not echoed on this path. Adds the `qrcode` package. (#590)

### Security
- **opentelemetry-api 1.45.1 in both images.** 1.45.0 parsed a long `tracestate` header in quadratic time. The archive never reads tracing headers, so this is hygiene. (#589)

## [9.3.7] - 2026-10-21

The backup image now archives when it is started with no command, which is how Unraid starts it. No migration. Docker deployments only need the new pins.

### Fixed
- **The backup image started with no command of its own now archives instead of printing its help.** Unraid's Community Applications template, and any `docker run drumsergio/telegram-archive` without a command, started the container, printed the CLI help and exited, which looked like a crash with no error. The image's default command is `schedule`, the same one `docker-compose.yml` has always passed. `python -m telegram_archive --help` still prints the help. (#584)
- **The `Session not authorized` error names a login command every deployment can run.** It pointed at `init_auth.sh` and `init_auth.bat`, which only exist in a checkout of this repository, so an operator who installed from Community Applications or from PyPI was told to run a file they do not have. It now lists the compose, plain Docker and pip forms, and links the login page. (#584)

### Added
- **[Run on Unraid](getting-started/unraid.md)**, a page for installing both containers from Community Applications: the folder ownership the image needs, the one-off login, and what the common failures mean. (#584)

### Changed
- Pillow 13.0.0. (#587)

## [9.3.6] - 2026-10-21

A security update: the images stop trusting eight leaked certificate authorities. No migration, nothing else changes. Docker deployments only need the new pins.

### Security
- **The images no longer trust the eight eMudhra (emSign) intermediates whose private keys leaked in October 2026.** With those keys anyone could mint a certificate for any HTTPS endpoint the archiver or viewer calls, and the images accepted it: revocation is not checked outside browsers. certifi goes to 2026.10.19, which httpx reads, and both images upgrade the system `ca-certificates` to the trixie-security release that distrusts them, which aiohttp and the rest of Python's TLS read.

## [9.3.5] - 2026-10-20

A security update for aiohttp and five dependency updates. No migration, nothing else changes. Docker deployments only need the new pins.

### Security
- **aiohttp is 3.14.4, which closes GHSA-2g87-pp6c-29x5.** The advisory covers aiohttp 3.14.3 and older: several inputs could make it use memory or CPU without bound. aiohttp comes in through pywebpush, which sends the viewer's push notifications, and the real-time notifier uses it too. (#582)

### Changed
- FastAPI 0.143.3, ijson 3.6.0, py-vapid 1.9.6, and the development tools ruff 0.17.1 and pre-commit 4.7.0. (#581)

## [9.3.4] - 2026-10-19

Two fixes: the viewer no longer stalls in a chat full of large videos, and a long message written with Telegram's rich text editor is stored whole. No migration. Docker deployments only need the new pins.

### Fixed
- **A chat with many large videos loads its photos and older messages again.** Every video in the chat was drawn as a player that started fetching its file as soon as the chat opened. Over plain HTTP a browser allows about six connections to one server, the videos held all of them, and the chat's photos and the request for older messages waited behind them for good, so photos stayed blank and scrolling up loaded nothing. A video in the chat, in an album and in the info panel is now its thumbnail, and nothing fetches the file until you open it. A video with no thumbnail shows its box and the play mark, and a video whose file is gone from the disk still says so. Video thumbnails are now made for files over 200 MB too; they were refused before, which is why some large videos had none in the shared media grid either. (#578, #579)
- **A long message written with the rich text editor is stored whole.** Telegram delivers such a message with its text cut short and a flag saying more exists. The backup and the listener now fetch the rest before storing it, and when that fetch fails an archived complete text is never replaced by the shorter one. (#577)

## [9.3.3] - 2026-10-12

Two fixes from a contributor. Migration 041 runs on start; on a database made by a release it does nothing. Docker deployments only need the new pins.

### Fixed
- **A restricted viewer's storage figure is the size of its own distinct files.** The archive stores one file per name and content hash and links it into every chat that holds it. Since 9.0 a restricted login saw that file counted once per chat, so its figure could pass the whole archive's. Now a file reposted across the viewer's chats counts once, and the figure never passes the archive-wide one. (#571)
- **A database from a `:dev` image of 2026-09-26 transcribes again.** The first build of migration 032 made `media_transcripts` without `copied_from_id` and `diarize`, and the later build never re-ran, so every transcription drain failed with `column media_transcripts.copied_from_id does not exist`. Migration 041 adds whichever of those columns is missing. (#572)

## [9.3.2] - 2026-10-08

Two dependency updates that close security advisories. No migration, nothing else changes. Docker deployments only need the new pins.

### Security
- **Mako is 1.4.3, which closes GHSA-5639-2j2p-m4mx.** The advisory covers Mako before 1.4.2. Mako comes in through Alembic, which runs the migrations.
- **multidict is 6.9.1, which closes GHSA-54p9-h82j-f925.** The advisory covers multidict before 6.9.1. multidict comes in through aiohttp, which pywebpush uses for push notifications.

## [9.3.1] - 2026-10-04

One change in the viewer: in a group several archived accounts hold, the account name on a message is the account's tag. No migration, nothing else changes. Docker deployments only need the new pins.

### Changed
- **In a group or channel several archived accounts hold, the account name on a message is the account's tag.** 9.3.0 drew the name in the tag's colour, mixed toward the bubble's text colour wherever the colour itself did not read on the outgoing bubble. In the dark palettes that left a pale tint, and two accounts were hard to tell apart. The name is now the tag from the chat list, the same small label on its own backing, so it keeps the account's full colour in every palette. Over a picture it stays part of the time pill. See [Multiple accounts](configuration/multiple-accounts.md#in-the-viewer).

## [9.3.0] - 2026-10-04

Pictures in the chat take the sizes Telegram Desktop gives them, custom emoji are drawn in reactions and in text, a private chat between two archived accounts shows each side, and the transcription queue drains every 15 minutes. Migration 040 runs on start and adds one table for custom emoji; nothing else changes in the database. Update both images together. After upgrading, run `telegram-archive check-media` and, if it reports photos without a size, `check-media --repair`. A script that reads a custom emoji entity's `document_id` from the viewer's API now gets a string. See [Upgrading to 9.3.0](operations/upgrading.md#upgrading-to-930).

### Added
- **Custom emoji reactions are drawn as their emoji.** A reaction made with a custom emoji, the premium kind from an emoji pack, showed a theatre-mask placeholder. The archive now fetches the emoji's file once, the way the Telegram apps do, at the next backup run or, for an emoji the listener saw, within about five minutes: 100 ids per request, at most 500 files per run and account, each file written once to `media/_emoji/<id>.webp`, `.tgs` or `.webm` and shared by every chat and account. The viewer draws it in the chip, and an animated one moves while it is on screen, at most three at once beside the four stickers. The ordinary emoji Telegram gives as its meaning stays in the page under the picture, so copying the chip gives it, a screen reader reads it, and a browser that cannot play the kind shows it. The fetch is always on, like profile photos, and logins whose downloads are off see custom emoji too. Migration 040 adds the `custom_emoji` table and a pending record for every custom emoji already stored as a reaction, so old reactions are drawn after the next backup. `backfill-details --apply` asks again for emoji that gave up, and `merge` copies the records and files the target lacks. Two routes serve them: `/api/custom-emoji` and `/media/emoji/{document_id}`. See [Custom emoji](configuration/media.md#custom-emoji) and [Upgrading to 9.3.0](operations/upgrading.md#upgrading-to-930).
- **Custom emoji in message text are drawn too.** A custom emoji inside a text showed only its ordinary emoji. Every message the backup or the listener stores, and every edit, now notes the custom emoji of its text, the backup fetches them with the reactions' ones, and the viewer draws them at the size of the text's emoji, the ordinary emoji staying under the picture for copy and screen readers. In the edit history an animated one shows its first frame. Messages archived before this release get theirs after `backfill-details --apply`.
- **A screen reader hears who spoke in a private chat.** On screen only the side of a message says who sent it. The first message of each run now carries a hidden name: "You", or the row's account when you can see more than one, for your own messages, and the chat's name for the other person.
- **`check-media --repair` fills the size of photos stored without one.** Releases before 7.32.0 stored no width or height for photos from the full pass, and the viewer now sizes each picture from them. For a photo in place with neither value, `check-media` reads the size from the file's header without decoding the picture, turned by its EXIF orientation, and `--repair` stores it. A dry run prints `Photos without size`, a repair `Photo sizes filled`, and a header it cannot read `Size not readable`. A stored size is never replaced and the file is never written. These counts do not change the exit code. See [check-media](reference/cli.md#check-media).

### Changed
- **A custom emoji's `document_id` is a string in the viewer's API.** In `raw_data.entities` of the messages, pinned and by-date routes, in message versions, and in the `new_message` and `edit` live frames, `document_id` is now a string of digits. A document id is larger than a JSON number holds in a browser, so the number lost its last digits and could name another emoji. A client that compares it as a number must read it as a string. The chat exports keep the number. See [Custom emoji](reference/api.md#custom-emoji).
- **A private chat between two archived accounts is drawn the way the Telegram apps draw it.** Each account keeps its own row of the conversation. In each row that account's messages are on the right and the other account's are on the left, so the two rows mirror each other. The messages carry no account name, since the header names the row's account. Before, every message sat on the right in both rows, each with an account name. Saved Messages, groups and channels keep their sides. See [Multiple accounts](configuration/multiple-accounts.md#in-the-viewer).
- **In a group or channel several archived accounts hold, the account name beside the time takes the account's tag colour.** It now matches that account's tag in the chat list. Before, it was grey, like the time. Where the tag colour reads at 4.5:1 on the outgoing bubble the name uses it as is. In the other palettes it is mixed toward the bubble's text colour until it does. The name is in bold, like the tag, so it stands apart from the time even where that mix leaves little colour. Over a picture the name keeps the time pill's colour. See [Multiple accounts](configuration/multiple-accounts.md#in-the-viewer).
- **Pressed files, a backlog and akou results are handled within 15 minutes, without waiting for the daily pass.** Since 9.2.0 the full pass runs once a day, and the transcription drain ran only at its end, so a pressed Transcribe button could wait up to a day. The `schedule` command now runs a drain every `TRANSCRIPTION_DRAIN_INTERVAL_MINUTES`, 15 by default, as well as after each pass. It needs no Telegram connection and runs during a pass too, never at the same moment as the pass's own drain. A drain with nothing to do reads the database only. It sends no request to the server and logs no info line. A file that is still missing does not start one. A drain logs its summary at info level only when it did something, and results collected from akou's event feed or the poll now count. A backlog drains at up to `TRANSCRIPTION_BACKFILL_PER_RUN` files per account every interval, up to 96 times what the daily pass sent, so on a paid or shared server set a larger interval, or `0` to keep only the drain after each pass. After a timer drain that ended on the server's side the timer waits twice as long, up to a day, so a server outage does not use up the retries of many files. Only the drain after a pass sends a missing file back to download. A file the listener is still sending is never sent a second time by a drain. The viewer's answer to a press past `TRANSCRIPTION_ASK_MAX_OPEN` now reads "Many transcripts are waiting to be sent. Try again later.", with a `Retry-After` of 15 minutes instead of an hour. See [When files are sent](configuration/transcription.md#when-files-are-sent) and [Upgrading to 9.3.0](operations/upgrading.md#upgrading-to-930).

### Fixed
- **A photo imported from an HTML export stores its real size.** The import took the width and height from the style of the export's thumbnail, which is the thumbnail's size, so the viewer drew such a photo at the thumbnail's size. It now reads the size from the photo file's header. A JSON export names the real size and keeps it. Photos imported before this release keep the stored thumbnail size; see [Upgrading to 9.3.0](operations/upgrading.md#upgrading-to-930).
- **Photos, videos and GIFs take the size Telegram Desktop gives them.** A single photo had no width of its own, so its bubble took the width of the sender's name or the time: a tall photo was drawn about 140 px wide, and a landscape photo under a short channel signature about 64 px. Videos and GIFs started at 300 by 150 and jumped when they loaded. Each picture now has a box set from its stored size before the file loads: scaled down to fit 430 px each way, 320 px for a GIF, three quarters of the screen width on a phone, and no wider than a bubble may be in a narrow window. The box is at least 100 px each way and at least 200 px wide in a bubble with a name, a caption or reactions; only these minimums make a box larger than its picture, so a 50 px picture is drawn at 100 px, as in Telegram Desktop. A picture that filling its box would cut by more than a quarter of its height, or at its sides, is drawn whole on a tint. The caption wraps under the picture instead of widening the bubble. An image sent as a file uses the same box and opens from the keyboard, and so does a GIF. A GIF that fails to load shows the placeholder instead of an empty box. The placeholder of a picture the archive does not show takes the box the picture would take, and in a short box it says the reason without the size, on up to two lines, so a phone reads it whole. An album is 400 px wide instead of as wide as its caption. A photo stored with no size shows a 4:3 box until it loads, and keeps its real shape after a jump to another message. See [Media](viewer/using-the-viewer.md#media).
- **A short message at the bottom of the viewer no longer cuts words in two.** On a phone a message that took two lines, such as a refused transcript press, broke inside words. It now wraps between words, and a long link or file name still wraps where it would overflow. The message also uses the width of the screen, up to 90%, so a short one fits on one or two lines instead of four.

## [9.2.1] - 2026-10-03

One fix for the map pictures: a short FloodWait no longer ends the run. No migration, nothing else changes. Docker deployments only need the new pins.

### Fixed
- **A short FloodWait no longer stops the map pictures and the details backfill.** Telethon sleeps a wait under the threshold only when it already knew about it; one the map request raises came straight back, and a 3 second wait ended the run. The map fetch now sleeps a wait up to `MEDIA_FLOOD_SLEEP_THRESHOLD` itself and asks again, and only a longer one pauses the pictures.

## [9.2.0] - 2026-10-03

Real-time capture is the default, animated and video stickers play, locations show their map picture, and files whose download stopped short are found and fetched again. Migration 039 runs on start and re-types old stickers; it touches nothing else. An install that set neither `ENABLE_LISTENER` nor `SCHEDULE` now runs the listener and one full pass a day. Update both images together: the viewer reads a listener heartbeat only the 9.2.0 backup writes. Run `telegram-archive check-media` once after upgrading. See [Upgrading to 9.2.0](operations/upgrading.md#upgrading-to-920).

### Added
- **Locations show their map, as in the Telegram apps.** A location, a venue and a live location now show the small map picture Telegram's own servers render for the point, with the pin drawn over the centre and the sender's picture in the pin for a live location. The title, the address or coordinates and the copy button stay under it, and a click still opens OpenStreetMap. The backup asks Telegram for the picture once, when it first stores the location, and again when it reads a live location at a new position, and keeps it as that message's media file (`map_<16 hex>.jpg` or `.png` in the chat's media folder), so the viewer serves it from the archive and no map server or other third party ever sees the point. The listener does the same with `LISTEN_NEW_MESSAGES_MEDIA=true`, so a new location shows its map at once. Pictures follow `DOWNLOAD_MEDIA` and `SKIP_MEDIA_CHAT_IDS`. A login without downloads, a location Telegram serves no picture for, and a picture that fails to load show the card as before. A later read of the message no longer resets the stored file of a location row. `backfill-details --apply` fetches the pictures of locations archived before this release, at most 500 per run, and reports them as saved, not served, with no point and deferred; it reads no message only to defer its picture, never asks again for a picture Telegram did not serve, and never clears a picture's path. No migration runs and no setting is added. See [Locations and contacts](viewer/using-the-viewer.md#locations-and-contacts).
- **Animated and video stickers play in the chat.** An animated sticker (`.tgs`) and a video sticker (`.webm`) loop while they are on screen and stop when you scroll away, as in the Telegram apps, where the viewer showed the text "Animated sticker". Every sticker sits in the same box, at most 200 px wide and 192 px tall. At most four animated stickers play at once, the newest to come into view first. A click, a tap, a hover or Enter plays one that holds still. Under reduced motion they hold their first frame and a click plays one once. The player is lottie-web 5.13.0, vendored and loaded only when the first animated sticker comes near the screen. The viewer serves `.tgs` files inline as `application/x-tgsticker`; `?download=1` still downloads them, and a login or share link without downloads still sees the Hidden placeholder. Safari and browsers on iPhone and iPad show the text "Video sticker" instead, since they cannot draw the clear background, and that text downloads the file for a login that may download. Lottie data is cleaned before it plays: an animated sticker cannot load fonts, pictures or scripts, which Telegram never puts in one. See [Media](viewer/using-the-viewer.md#media).

### Changed
- **The real-time listener is on by default, and the full pass runs once a day.** `ENABLE_LISTENER`, `LISTEN_NEW_MESSAGES_MEDIA` and `LISTEN_REACTIONS` now default to `true`, so new messages, their media, edits, chat actions and reactions are saved as they happen. `LISTEN_DELETIONS` stays `false`. `SCHEDULE` defaults to `0 3 * * *` with the listener on and keeps `0 */6 * * *` with it off, where the pass is the only capture; an empty value now uses the default too. The stock compose file leaves `SCHEDULE` to that default and `.env.example` no longer sets it. Hourly and other frequent full passes are deprecated with the listener on: they still work, and startup logs a note when `SCHEDULE` runs more than 4 passes a day. Startup logs one `Capture mode:` line in place of `Real-time listener: ENABLED`. The `ENABLE_LISTENER enabled` and `LISTEN_*` lines, and the `EVENT_WEBHOOK` lines, are now logged only by `schedule` and the standalone listener, the processes that run a listener; the viewer, the one-shot `backup` and the other commands no longer print them. An install that copied the old `.env.example` or compose file keeps `ENABLE_LISTENER=false` and the 6-hour schedule. See [Upgrading to 9.2.0](operations/upgrading.md#upgrading-to-920) and [Schedule and backup tuning](configuration/schedule.md).
- **A listener that restarts after a disconnect catches up on what it missed.** The listener now attaches its handlers before the shared connection is revived, then asks Telegram for the updates it missed, the request the official apps send on every new session. Updates from an outage longer than the Telegram library's own reconnect budget were dropped before, because the library replayed them while no handler was attached. A process restart still replays nothing; the startup backup covers new messages. See [Catching up after a disconnect](configuration/listener.md#catching-up-after-a-disconnect).
- **`telegram-archive status` reports a listener that is not running.** With `ENABLE_LISTENER` on, the command exits 1 and names the account when fewer listeners run than accounts are configured. A running listener now stamps a heartbeat in the database every 30 seconds, and a listener counts as running only while that stamp is under three minutes old, in the command, the viewer's **Live** line and Archive status alike. Before, a container that was killed, ran out of memory or lost power left the listener marked as running until a clean start cleared it. Archive status names such a listener with "A listener is not running". With a daily pass, the schedule check alone would take about two days to notice a stopped backup. See [status](reference/cli.md#status).
- **The sidebar says Live while the full pass runs.** With a listener active the status line under the archive's name reads **Live** with the start of the last full pass, for example `Live · full pass today at 03:00`, and stays **Live** during a full pass; the tooltip says when one is running. **Last backup did not finish** still shows first for the master login. See [Chat list](viewer/using-the-viewer.md#chat-list).
- **The listener downloads at most 3 media files at once per account.** Every live update runs on its own, so a catch-up that replayed an outage started a download for every replayed photo or file together on the one Telegram connection, and they ran into rate limits together. The message is still saved at once; only its file waits for a free slot.
- **A backup without a viewer logs one warning for live updates, not one per message.** On SQLite the listener pushes each live update to the viewer over HTTP. When the viewer is not running, the first failed push logs a warning and the next ones are logged at debug level until a push succeeds.

### Fixed
- **A video or audio file whose download stopped early is found, refused and downloaded again.** A release from late 2025 stored some short downloads as complete files: an MP4 with no index, which no player opens and the transcription drain failed three times. `check-media` now counts such a file as cut short (no `moov` box, or a box that runs past the end, at a size that is a multiple of 128 KiB), a dry run exits 1 on it, and `--repair` marks it to download again. The backup and the listener refuse a download shorter than the size Telegram declares for a document or a photo, and replace an existing short file only when its bytes are the start of the new download, so every link to it reads the complete file. When they are not, the short file stays and the complete download is kept beside it. A transcription failure about the earlier bytes no longer counts toward the three. The viewer shows a file marked to download again as not downloaded yet instead of missing from the archive disk, without loading its old bytes, and each message's `media` in `/api/chats/{ref}/messages` gains `downloaded`. See [A file cut short](configuration/media.md#a-file-cut-short).
- **Video stickers were archived as videos.** Telegram lists a video sticker's video details before its sticker details, and the backup stopped at the first. Both the scheduled backup and the listener now archive it as a `sticker`, the way the Telegram apps decide it. Migration 039 files the video stickers and animated stickers older releases stored as `video` or `document` as stickers. See [Upgrading to 9.2](operations/upgrading.md#stickers-92).
- **Files with stickers drawn on them were archived as stickers.** A video, GIF or picture someone decorated with stickers carries a mark Telegram names "has stickers", which the backup took for a sticker. It is now archived as the video, GIF or file it is. A row already archived this way is corrected when a backup reads its message again.

## [9.1.0] - 2026-10-02

The backup can reach Telegram through an MTProxy. No migration runs and nothing changes for an install that does not set a proxy. Docker deployments only need the new pins.

### Added
- **The backup can reach Telegram through an MTProxy.** `TELEGRAM_PROXY_TYPE=mtproxy` with `TELEGRAM_PROXY_ADDR`, `TELEGRAM_PROXY_PORT` and the new `TELEGRAM_PROXY_SECRET` sends every Telegram connection through a Telegram MTProxy: the login, the scheduled backup, the real-time listener and the helper scripts. The secret is 32 hexadecimal characters, optionally prefixed with `dd`, in any letter case. A FakeTLS `ee` secret, or any other form, stops startup with an error that names the variable and never shows the value. With MTProxy, a username, a password or `TELEGRAM_PROXY_RDNS=true` stops startup, and so does a secret set with SOCKS5. The secret is never logged, and `scripts/restore_chat.py` no longer logs the address it connects to. See [SOCKS5 or MTProxy transport](getting-started/telegram-login.md#socks5-or-mtproxy-transport).

## [9.0.0] - 2026-10-02

The archive keeps more of what Telegram changes. An edit that replaces a photo or file keeps the old one, reactions keep every state the archive saw, and polls and link previews keep their later states. Locations, venues and contacts show as cards, the chat list shows each chat's newest message, and both chat exports list every kept version and media. `check-media` finds media files that are gone and puts them back, and `backfill-details` fills details older releases did not store. Several changes break scripts and API clients: read [Upgrading to 9.0](operations/upgrading.md#upgrading-to-90) first. The first start runs migrations 034 to 038.

### Added
- **Both chat exports list each message's media and every kept version, and say which messages were deleted or edited.** The viewer's **Export chat** and `telegram-archive export` give each message a `media` list, its current media with `media_id`, type, file name, size, MIME type, width, height and duration, and a `versions` list, every earlier version the archive kept of it, oldest first, whatever the version's date. Each version has `text`, `date`, `captured_at`, `source`, `entities`, `rich_message` and `media`: the earlier media an edit replaced, under the version it was shown with, paired as the edit history pairs them. Earlier media with no text version of its moment is listed as its own entry, with `text` null and `media_only` true. No file path and no file leaves the archive. The viewer's export also gains `is_deleted`, `deleted_at`, `edit_date` and `edit_hide`, which the command already had, so a deleted message no longer reads as a live one and an edit time moved only by a reaction no longer reads as an edit. A transcript of a replaced voice note used to name a media the file never listed. Now each transcript's `media_id` matches a media on its message or under one of its versions. Each export reads its messages, versions, media and transcripts from one snapshot, so a backup running meanwhile, the voice and audio twin cleanup included, cannot make them disagree. The viewer's export still streams its messages one at a time however long the chat, after reading the chat's transcripts for the date window up front, and keeps its date window and its access rules. It stops with an error rather than write a message without its versions. See [Export](reference/api.md#export).
- **Locations, venues, live locations and contacts show as cards.** The viewer draws a location as a card with a pin, its coordinates and their accuracy, a venue with its name and address, a live location with the sender's picture and when the archive last saw a position, and a shared contact with initials, name and phone, with buttons to call and to copy. A location card opens the place on OpenStreetMap in a new tab: it needs no account and carries no ads or ad trackers, and the viewer loads no map tiles and sends nothing until you click. A live location card never says the share is live now, since the archive does not follow it as it moves. Replies, the pinned bar and a folded deleted message name them as Location, Live location and Contact, and a reply to a venue reads `Location, <name>`. A message archived before these details were kept shows its card with `Details not archived`, and the empty placeholder file an older release left on some of these messages is no longer offered as a download. The info panel no longer lists that file either, and a poll whose details are not archived shows a Poll chip that says so, in place of a file placeholder. These cards replace the venue and live location chips. The viewer's chat export carries the details as `media_payload`, and `/api/chats/{ref}/messages` adds `reply_to_media_title` for a reply to a venue. See [Locations and contacts](viewer/using-the-viewer.md#locations-and-contacts).
- **`backfill-details` fills old locations, venues, live locations, contacts and polls, and the hidden-edit flag.** A new command asks Telegram again for archived messages of these kinds whose details are missing, and for messages archived before this release with an edit time, no hidden-edit flag and no kept earlier version, each message once, 100 per request with a pause between requests, waiting out a FloodWait. It adds only the missing key under `raw_data` and never replaces text, dates, reactions or a detail already stored. Chats and messages Telegram no longer serves are skipped and counted. It also clears the placeholder path that releases up to 7.28.0 left on location, contact and poll rows. A path is cleared when the details are stored, or when the file is missing, empty or a broken link. A contact's vCard file is read into its details first when Telegram no longer serves the contact. Any other file keeps its path. The row stays and no file on disk is changed. When the media folder is missing or empty where the command runs, every path is kept, and so is the path of a message Telegram did not answer because of an error. A FloodWait too long to wait out stops the run, which says so; run it again later. It stores the hidden-edit flag only when Telegram returns the edit time the archive holds, so a reaction loses its pencil and a real edit keeps it; a message with a later edit time is counted and left for the next backup. It is a dry run unless given `--apply`. The rows still missing details or a flag are the work list, so a stopped run resumes when run again and a second run fills nothing. No migration runs. See [Fill old locations, contacts, polls and edit flags](operations/maintenance.md#fill-old-locations-contacts-polls-and-edit-flags).
- **Reactions taken back show in the bubble, partial drops and returns included.** The archive already kept a reaction that was taken back, but the viewer showed only the live ones. After the live chips, a quiet chip with an undo arrow and a count opens the reactions taken back, each emoji with its latest drop and when the archive noticed it. A count that drops without reaching zero reads as how many went of how many there were, "2 of 7 · 11:14", and a reaction taken back and given again stays in the list with when the archive saw it again, "1 · 11:08, back 11:12". A live reaction frame follows the same rule. The chip is a button, reachable by keyboard and touch, and its text keeps 4.5:1 in every theme. `/api/chats/{ref}/messages` returns them beside `reactions` as `removed_reactions`, one entry per emoji from the reaction history: `count` (how many went), `count_before`, `removed_at` and `back_at`. An emoji that came back is in both lists. They come from the same read as the messages, so every viewer restriction applies. See [Reactions, edits and deletions](viewer/using-the-viewer.md#reactions-edits-and-deletions) and [Messages](reference/api.md#messages).
- **What changed for one chat.** **More actions**, **What changed in this chat** and the same row in the chat's info panel open the What changed feed narrowed to that chat, with the chat as a chip whose cross widens it back to every chat. For a channel or group that several accounts hold, it lists what any of them captured, each change once. A private chat lists only the conversation of the account you opened it from. The **Deleted messages** and **Edited messages** rows keep opening the chat's own Deleted only and Edited only modes. `/api/changes` takes `chat_ref`, a read-only filter that keeps the viewer's chat and account restrictions: a chat the viewer cannot see answers 404, like an unknown one. See [What changed](viewer/using-the-viewer.md#what-changed).
- **The chat list shows each chat's newest message.** The second line of a chat row is now the newest message not deleted in Telegram, the way Telegram's own list shows it: the sender's first name first in a group, `You:` for the account's own message, and a word for a message with no text, such as `Photo`, `Voice message`, `Location` or `Contact`. A poll shows its question. A message deleted in Telegram is skipped in the list and still shows in the chat with its mark. The kind of chat and its member count move to the line's tooltip and the info panel, and fill the line when a chat has no message to show. `/api/chats` returns the preview with every row as `preview`: the text on one line and cut to 100 characters, the sender's label, the kind, the date and whether the account sent it. It is read in one query per page from the copy of the chat the row opens, under the same restrictions as the chat's messages, so a viewer limited to some accounts, a share link and a login without downloads see only what they could open. The chat's last message date and the order of the list are unchanged. See [The chat list preview](reference/api.md#the-chat-list-preview).
- **The messages list and both exports return the reaction history.** `/api/chats/{ref}/messages`, the viewer's **Export chat** and `telegram-archive export` give each message a `reaction_history` list: every state of its reactions the archive kept, oldest first, with `emoji`, `count`, `previous_count`, `observed_at` and `source`. On the messages list a busy post returns its 20 newest states, plus each emoji's newest state, latest drop and return, and `reaction_history_omitted` says how many older states it left out; the exports return every state. It comes from the same reads as the rest of the message, so every viewer restriction applies, and each export reads it from the same snapshot as the messages. See [Messages](reference/api.md#messages) and [Export](reference/api.md#export).
- **Reactions taken back in What changed.** The filter gains **Reactions taken back**, unticked until you tick it, since reactions come and go far more often than deletions and edits. Each card shows the message with the bubble's dashed chip, the emoji and how many went, "2 of 7" when some stayed. The cards read from the reaction history, which also holds the removals kept before 9.0, under the same restrictions as the rest of the feed, and What changed for one chat lists them too. `/api/changes` returns them as `kind` `reaction` with `reactions=true`, and leaves them out otherwise. See [What changed](viewer/using-the-viewer.md#what-changed) and [Search, tags and the change feed](reference/api.md#search-tags-and-the-change-feed).
- **`telegram-archive check-media` finds media files that are gone, and puts them back.** It checks every downloaded media row of every account and counts broken links (a link into `media/_shared` whose shared file is gone) and missing files (nothing at the row's path). With `--repair` it puts back each file a copy of which is already on disk, never replacing anything, and marks the rest not downloaded so the next backup run fetches them from Telegram. Without `--repair` it changes nothing and exits 1 when something is missing. It reads the database and stats each row's path, and never walks the media folder. See [check-media](reference/cli.md#check-media).
- **Polls and link previews keep their later states.** A poll's votes, results and closing, and a link preview Telegram fills in or changes, were never seen after the first capture. Each later state is now added to a new table, `message_snapshots`, with when the archive saw it and the path that saw it: the listener from edit events and poll updates, the sync and a backup from their reads. A state equal to the newest kept one adds nothing, and nothing is ever updated or removed except by `DELETION_MODE=hard` or deleting a chat. The viewer shows the newest state: the poll's results and total, **Final results** once closed, and the newest card. A quiet "updated" with the time follows when it differs from the first capture. `/api/chats/{ref}/messages` returns the newest state of each kind as `snapshots`, and both exports list every state per message beside its media, versions and reaction history, under the same chat and account restrictions, and the command's `statistics` count them as `total_message_snapshots`. `telegram-archive merge` and the move to PostgreSQL copy them. Live locations are not followed. Upgrading runs migration 038. See [Poll and link preview snapshots](reference/api.md#poll-and-link-preview-snapshots).
- **A backup run says when it meets media files behind broken links.** Without `VERIFY_MEDIA`, nothing told an operator that rows said downloaded while their link into `media/_shared` pointed at nothing. A backup run that reads such a row now ends with one warning: how many it met and the `telegram-archive check-media` command to run. It counts only the rows the run reads, scans nothing more, and logs no path, chat id or file name. Run `check-media` once after upgrading to 9.0.

### Changed
- **Clicking a chat's name in the header opens its info panel, for every kind of chat.** It used to work only in a private chat, where it opened a smaller details window, and did nothing in a group, a channel or a topic. Now the name, and on a phone the photo beside it, open the info panel for every chat, as a tap on the title does in Telegram. It is one button inside the chat's heading, reachable with the keyboard, and closing the panel puts focus back on it. With the panel already open, it scrolls the panel back up to the chat. The chat information button still opens and closes the panel. The details window still opens from a sender's photo in a message. See [Info panel](viewer/using-the-viewer.md#info-panel).
- **Breaking: both chat exports drop the flat `message_versions` list.** Each message's `versions` is now the one complete list. The flat list was picked by the version's own date, so it could hold versions of messages outside the window, and in the command's file it did not say which account kept each version. A script that read `message_versions` must read each message's `versions`. In the command's file, `total_message_versions` now counts the entries under the messages. See [Upgrading to 9.0](operations/upgrading.md#exports-90).
- **A replaced photo shows at once in an open chat.** The listener's live `edit` frame now carries the message's current media when the edit replaced the photo or file, in the shape the messages route gives it: the `{message_id}_{type}` key, the ref-addressed URL with its `?v=` cache key, and no URL or path for a login whose downloads are off. The viewer swaps the new media into the bubble at once, a video, a GIF or a round video with a new player so the new clip plays, for an older message too, and while a search, a filter, a jump to a pinned message or the pinned messages list is open, which the refresh of the newest 50 messages never reached. The pinned messages list now takes edits of its text as well. When the new file is not downloaded yet, the frame carries the pending row, as a reload would show it. A frame that would pass PostgreSQL's notification size limit drops the formatting first, then the media, and never the text. See [Live updates and notifications](viewer/live-updates.md).
- **Breaking: the live `new_message` frame's media has the messages route's shape.** Its nested `media` used to pass on the storage id, which spells the chat id, and had no URL, so a live row showed no photo until the next refresh. It now carries the `{message_id}_{type}` key as `id` and a `url`, and a login whose downloads are off gets no URL and no path. See [Live updates over WebSocket](reference/api.md#live-updates-over-websocket).
- **Breaking: a message with no formatting is stored with an empty list.** The backup, the listener and the sync stored formatting only when a message had some, so a missing key meant either "none" or "archived before formatting was kept", and formatting added later to a plain message was filled in silently. A message with no formatting is now stored with `entities: []` in `raw_data`, and an edit that removes all formatting leaves that list, so bold added to a plain message is an edit like any other formatting-only edit (see Fixed). A script that took a missing `entities` key to mean "no formatting" should treat `[]` the same way. A message archived before this release keeps the old rule: its formatting is unknown, is filled in without a version, and a read that finds it still plain leaves it unknown. An empty list never replaces other extras another writer stored. See [Edits](configuration/listener.md#edits).
- **Breaking: the listener keeps an edit of a message it has not stored yet, and counts it apart.** An edit to a message that was not in the archive was dropped, so the newest text waited for the next backup run, or was lost when no run read the message again. With `LISTEN_NEW_MESSAGES` on, the listener now stores the message with its current text and edit time, the way it stores a new message, and quietly: the message is not new, so no notification is sent, no `message_edited` webhook fires and no live frame goes out. When a backup run read the older text in the same moment, that text is kept as an earlier version. The listener's stop statistics count such an edit as **Stored as new messages**, no longer as a skipped edit. An edit the listener could not store either, such as with `LISTEN_NEW_MESSAGES=false`, still counts as skipped. See [Edits](configuration/listener.md#edits) and [Checking that it runs](configuration/listener.md#checking-that-it-runs).
- **The optional akou service in `docker-compose.yml` and the transcription guide pin `drumsergio/akou:0.5.4`.** akou 0.5.4 writes the final transcript with Qwen whenever Qwen is downloaded and shows how far a long pass is. Its HTTP API only adds fields, so the archive needs no change. See [Transcription](configuration/transcription.md).
- **What changed for one chat opens on All time, and its period is not remembered.** It used the period remembered for the feed for every chat, so a reader who had looked at the last 24 hours saw only a day of the chat's changes, and a period picked in the chat's feed became the feed for every chat's period too. A chat's feed is short, so it now opens on All time, and a period picked there lasts while it is open. The feed for every chat keeps its own remembered period. See [What changed](viewer/using-the-viewer.md#what-changed).
- **Breaking: `raw_data.poll` and `raw_data.webpage` keep the first capture.** A backup that read a message again used to replace them with what it saw, so the first capture was lost. They now stay as first captured, a missing one is filled once, and each later state goes to `message_snapshots`. A reader that wants the newest poll results or preview reads `snapshots` in `/api/chats/{ref}/messages` or in either export. See [Poll and link preview snapshots](reference/api.md#poll-and-link-preview-snapshots).
- **Breaking: `MASS_OPERATION_THRESHOLD` counts deletions only.** Edits are no longer limited (see Fixed), so a threshold set to slow down edits no longer touches them. See [Mass-operation protection](configuration/listener.md#mass-operation-protection).
- **Breaking: transcript presses are limited for every login but the master.** Past `TRANSCRIPTION_ASK_RATE_LIMIT` presses in 10 minutes from one client (30 by default), or while `TRANSCRIPTION_ASK_MAX_OPEN` pressed files (50) wait for the backup, the transcript POST routes answer 429 with `Retry-After`. In an open viewer a press on a file already transcribed or skipped returns that result and queues nothing. A script that presses many files must handle 429, or set the limits to `0` (see Security). See [Transcripts](reference/api.md#transcripts).

### Fixed
- **A media volume that is not mounted no longer marks files as not downloaded.** The transcription drain, `check-media --repair` and `VERIFY_MEDIA` marked a file not downloaded when its path held nothing. With the media volume not mounted, or a network share that dropped, every file reads that way, so the drain marked a few dozen files each run, their downloads failed until they gave up, and once the volume was back they stayed hidden from the gallery with nothing to bring them back. A file is now marked only when it is provably gone: the media folder is there and not empty, and the row's folder exists under it. Otherwise the row stays as it is: the drain records the file as missing, as 8.18 did, `VERIFY_MEDIA` skips the run with a warning, and a failed download of a file a row already holds leaves the row's flag alone. `check-media` says the media folder is not visible and exits 1 without changing anything. `check-media --repair` also marks downloaded again a row marked not downloaded whose own file is back at its path, so rows a past outage left behind come back. See [A missing shared file](configuration/media.md#a-missing-shared-file) and [check-media](reference/cli.md#check-media).
- **A replaced photo is found after a reaction, and an old file name no longer freezes a download.** A reaction moves Telegram's edit time and hides the edit before it, and a replacement was taken only from an edit Telegram shows. So a photo swapped while the listener was away was never found once someone reacted, and a pending download of it was skipped on every run until it gave up. A hidden edit newer than the edit the archive holds now counts: the old media is kept as a version and the new one downloaded. A row whose Telegram id was only guessed from an old file name, such as a name that starts with a long number, no longer counts as holding other media, so its download goes ahead. See [Edits](configuration/listener.md#edits).
- **A poll update for a poll the archive does not hold looks it up every 6 hours, not every 10 minutes.** The lookup reads the whole messages table, and such polls are mostly in chats the archive does not keep. A poll the listener stores replaces the cached miss at once. See [Polls and link previews](configuration/listener.md#polls-and-link-previews).
- **A repaired disk or server is enough for transcription to resume.** Every failed attempt used to count toward the limit of three, whatever its reason, so a file that failed three times because its shared file was missing, or because the transcription server's engine was down or lost the job, was never tried again after the repair. Only failures about the file itself now count toward the three. A file that was missing or unreadable is checked on every drain and sent once it is back, and nothing new is stored while it stays broken. A failure that was the server's (`engine_unavailable`, `models_missing`, `model_download_failed`, `not_found`, `expired`, `invalid_job`, `invalid_json`) is retried once the server has finished another transcript since. Until then each drain sends one such file as a test, after a wait that doubles with each failed attempt, so a server that is still broken adds one row a drain, not one per file. Ten failed attempts in all still end the retries. The rule reads the reasons already stored, so files that failed this way before the upgrade are picked up too, with no migration and no row deleted. See [Retries](configuration/transcription.md#retries).
- **A location or a shared contact keeps what it says.** The archive kept only the kind of a plain location or a shared contact, not its coordinates, name or phone. The backup and the listener now keep a location under `raw_data.geo` (`lat`, `long`, `accuracy_radius`) and a contact under `raw_data.contact` (`first_name`, `last_name`, `phone_number`, `vcard`, `user_id`), through the same builder that keeps venues, live locations and polls. Venues gain `venue_id`, `venue_type` and `accuracy_radius`, and live locations `heading`, `accuracy_radius` and `at`, the time of the position. The listener now keeps polls too, which only the backup kept before. A Telegram Desktop JSON import keeps locations, venues, live locations, contacts and polls under the same keys. Messages archived before this release keep only their kind until `backfill-details` fills them in. None of these details is ever written to the logs. See [Media](configuration/media.md).
- **A later read no longer drops a poll, a location or a contact.** A message upsert replaced `raw_data` whole when the new read carried anything, so `import --merge` of a forwarded message dropped an archived poll, venue or live location. A payload the archive holds and the new read lacks is now kept. A newer read from Telegram still replaces a location, venue or contact payload. A poll keeps its first capture, and its later tallies go to `snapshots`. An import never replaces a payload the archive holds, since an export carries less than Telegram served (no poll option ids, no vCard, no venue provider), and only fills one the archive lacks. A live location keeps every position the archive's reads saw: the newest is on top and the others are listed under `earlier`, and a read with no point never replaces one.
- **A partial reaction snapshot no longer marks a reaction as taken back.** Telegram can send reactions flagged `min`, which may leave out the account's own reaction. The live reaction handler and the backup's message read reconciled them anyway, so the account's own reaction could show as taken back when nobody took it back. The backup now stores a `min` snapshot only for a message that has no reactions stored yet, where it cannot mark anything as taken back, and skips it otherwise. The listener skips a `min` update: it is not written and the viewer gets no live change for it. In both cases the reactions catch up at the next full snapshot, from a backup or the re-sweep (`REACTION_RESWEEP_DAYS`).
- **A burst of reactions no longer drops real edits.** Telegram sends many reaction changes as edit events. The listener's mass-operation protection counted them together with edits and deletions, so a burst of reactions could use up a chat's budget and the next text edits in that chat were dropped for 30 seconds. Edits are no longer rate limited, since an edit keeps the earlier text and its formatting as a version. Deletions keep the same limit, and now have the whole budget to themselves, since edits no longer use it up. `MASS_OPERATION_THRESHOLD` now counts deletions only. See [Mass-operation protection](configuration/listener.md#mass-operation-protection).
- **A reaction no longer marks a message edited.** Telegram moves a message's edit time when only its reactions change, and flags that edit as one not to show. The archive stored the time and dropped the flag, so a message first archived after a reaction showed a pencil with no earlier text. It now keeps the flag in `messages.edit_hide`, beside `edit_date`, and a message with a hidden edit and no earlier text kept is not edited in the bubble, the **Edited only** list or the chat's `edited_messages` count. Both exports, the messages list and the live `edit` frame carry `edit_hide`. Messages archived before this release have no flag and read as edited until a backup reads them again: a re-scan, a gap fill or a `SYNC_DELETIONS_EDITS` pass fills the flag when the edit time is the same, and changes nothing else. `backfill-details --apply` fills it for every chat in one pass. Upgrading runs migration 034. See [Reactions, edits and deletions](viewer/using-the-viewer.md#reactions-edits-and-deletions).
- **An edit keeps the earlier formatting, and an edit of the formatting alone is an edit.** Each version in `message_versions` now keeps its formatting in a new `entities` column, and a Rich Text Editor message's block tree in `rich_message`, so an edit no longer replaces bold, links, spoilers or headings in place and loses them. An edit that changes only the formatting, which used to leave no version and no pencil, now keeps a version and moves the edit time, like any edit. A live edit with other formatting in the same second as the last one counts too, since bots often edit twice a second, and each such edit keeps its own version. A message archived before formatting was captured has none on record, so an edit time that moved with the same text fills its formatting and is not counted as an edit. An edit Telegram hides (a reaction) is still not one, and replaces no formatting, and a version kept after one is dated at the send time. A backup read or an import that is not an edit keeps the archived formatting and only fills it where the archive had none. Each version also names the path that saw it in a new `source` column: `listener`, `sync`, `backup` or `import`. `/api/chats/{ref}/messages/{id}/versions` and both exports return `captured_at`, `source`, `entities` and `rich_message` per version, and the live `edit` frame carries the new `entities`, so an open chat shows a formatting-only edit at once. A frame whose entities would pass PostgreSQL's notification size limit goes without them, and the open chat keeps the formatting it shows. The edit history draws every version with its own formatting, the way the bubble does, marks a formatting-only edit, and says "at least 3 edits" when a version came from the sync, a backup or an import, which read only the text current at that moment, or when the archive first saw the message already edited. Versions from before this release have none of the new columns set, and count the same way, since where they came from is unknown. Upgrading runs migration 035. See [Reactions, edits and deletions](viewer/using-the-viewer.md#reactions-edits-and-deletions).
- **An edit that replaces a photo or file keeps the old one and downloads the new one.** Telegram lets a sender swap the media of a message. The listener, the sync and a backup read compared only the text, so the old file stayed, the new media was never downloaded, the new caption sat beside the old picture, and `VERIFY_MEDIA` could fetch the new media into the old row once the old file went missing. The archive now records Telegram's id of each photo and document in `media.telegram_file_id`, and reads it from the file name for older rows. When a message carries another id, the old media row is kept in a new `media_versions` table with its file, beside the text it was shown with, and the new media is downloaded into the message's media row under the usual rules (`SKIP_MEDIA_CHAT_IDS`, `MAX_MEDIA_SIZE_MB`, the media type filters). An edit that swaps only the media is an edit. `VERIFY_MEDIA` never moves or refills an old version's file. The edit history shows the earlier media on the version it belonged to, and the versions endpoint returns it as `media` with a `/media/{chat_ref}/{message_id}_v{n}` URL, `n` counting the message's earlier media from 1. The current media's URL changes too, so a browser never shows the old picture from its cache. Only an edit Telegram shows replaces media: a read with no edit time, a reaction (a hidden edit) and a read older than an edit the archive already holds replace nothing, and a link preview's card picture, which Telegram can change for a message nobody edited, is not compared. A download still running when an edit replaces the media never puts the old media back as current, and a file a backup read and downloaded while the listener stored other media is kept as earlier media. `VERIFY_MEDIA` and the pending downloads move the edit time when they find a replacement, as the sync does. The earlier media keeps its skip reason and when it was first seen, and its transcripts stay in both exports and in search. `DELETION_MODE=hard`, deleting a chat and `SKIP_MEDIA_DELETE_EXISTING` remove earlier media with the rest; `telegram-archive merge` and the move to PostgreSQL copy it. Media imported from a Telegram Desktop export has no Telegram id and is not compared, nor is an older file name that starts with a number shorter than Telegram's ids, such as a phone's timestamp. Upgrading runs migration 036. See [Edits](configuration/listener.md#edits).
- **Reactions keep every state the archive saw.** A count that dropped without reaching zero, say from 7 to 5, was written over the earlier count, and an emoji that was taken back and given again lost its removal. A new `reaction_history` table now keeps one row per state of an emoji on a message: `count` (0 when taken back), `previous_count`, `observed_at` and `source` (`listener`, `backup`, or `baseline` for rows copied when the history began). The listener and the backup add a row whenever a count differs from the newest one kept, and never change or remove a row. It stores counts per emoji, like `reactions`, never who reacted. `DELETION_MODE=hard`, deleting a chat and `EXCLUDE_DELETE_EXISTING` remove a message's history with its reactions; `telegram-archive merge` and the move to PostgreSQL copy it. Upgrading runs migration 037, which seeds the history from the reactions already kept. See [Reactions](configuration/listener.md#reactions).
- **A shared media file is no longer lost behind a link, and a lost one comes back.** A chat folder link could point at a `media/_shared` file that was gone while its row still said downloaded. Older code moved a freshly published shared file into one chat's folder when that chat's symlink failed, which left every other link to it pointing at nothing, and migration 013 then pointed legacy channel rows at their marked-id folder while the files stayed in the plain-id one. Nothing noticed: `VERIFY_MEDIA` trusted every symlink, the download path trusted any entry that existed, and the viewer served the plain-id copy through its legacy fallback. Now a link whose shared file is gone counts as missing everywhere. `VERIFY_MEDIA`, the transcription drain and the new `check-media` command restore it from a copy already on disk: the same name elsewhere in `_shared`, the chat's other id-form folder, or another row with the same content hash. With no copy, the row is marked not downloaded, and the download fills the shared file under the name the link holds, so the link is never rewritten. The transcription drain no longer spends a failed row on a file it can restore or fetch again. A failed symlink now gets a copy and never moves the shared file. Links into a store this process cannot follow, such as git-annex, are still trusted and left alone. See [A missing shared file](configuration/media.md#a-missing-shared-file).
- **A removal the operator asked for no longer takes what something else still uses.** `YOUTUBE_VIDEOS_DELETE_EXISTING` deleted a shared file once no row held its content hash, but rows from before content hashing carry no hash, so a file such a row still used could go. It now keeps a shared file while any row or earlier media of any account names the file or holds its hash, or any chat folder links to it. `SKIP_MEDIA_DELETE_EXISTING` and the YouTube cleanup delete their rows first and then keep each chat-folder file another account's row still names, and `EXCLUDE_DELETE_EXISTING` keeps a chat's media folder while another account still archives the chat. The sharding migration also repoints links named differently from the shared file they point at, which content deduplication creates, before it moves the file.
- **Shared Media shows a preview on every tile loaded by scrolling, not only on the first page.** The tiles of the second and later pages, loaded as you reach the end or with **Load more**, kept their placeholder for good. The viewer added them to the grid without telling the queue that hands out previews a few at a time. They now join that queue like the first page. See [Shared media](viewer/using-the-viewer.md#shared-media).
- **The pinned messages list shows a message the way the chat shows it.** The pinned-only view draws the pinned list with the chat's own bubble, but the list carried no reactions and none of the reactions taken back, and since this release a pinned poll or link preview would have stayed at its first capture. `/api/chats/{ref}/pinned` now returns `snapshots`, `reactions`, `removed_reactions`, `reaction_history` and `reaction_history_omitted` for each message, read the way the messages route reads them, the history capped the same way, in four batched statements whatever the number of pins. See [Messages](reference/api.md#messages).
- **`scripts/restore_chat.py` sends every file of a message again.** Since both exports list a message once with all its media, the restore read only the first file, so a message with several files went back with one. It now sends each file as its own Telegram message: the first with the text and each other one after it without text, in the order the exports list media: downloaded first, then by media id. The text is still sent once. A file that hits a flood or slow-mode wait is sent again after the wait, so the files after it are not dropped.

### Security
- **A login whose downloads are off no longer receives a shared contact's vCard.** The archive now keeps a contact's vCard text under `raw_data.contact.vcard`, where releases up to 8.18 kept it as a file such a login could not download. The messages route, the pinned list, the date jump and the live `new_message` frame now leave the vCard out for that login and keep the name, the phone and the rest of the card, which is all the viewer shows. Every other login still gets it. See [No-download logins](viewer/access.md#no-download-logins).
- **virtualenv 21.14.2 in the development lockfile.** It closes two advisories: seed wheels downloaded without an integrity check, and prompt values written into `pyvenv.cfg` without sanitizing line breaks. virtualenv comes in only through `pre-commit`, so the wheel and the Docker images do not change.
- **urllib3 2.8.0.** The lockfile, and so the images and the wheel's pinned install, move urllib3 from 2.7.0 to 2.8.0, which closes three advisories: an HTTPS proxy TLS configuration that could be ignored (GHSA-8988-9cw3-xx77), an unbounded chunk-size line read into memory (GHSA-vxq7-64xx-v4gw) and an infinite loop in chunked deflate streaming (GHSA-gh4c-6fx4-qh6g). The archive only reaches urllib3 through `requests`, in the transcription provider adapters.
- **An open viewer can no longer queue unlimited transcription work.** With `ALLOW_ANONYMOUS_VIEWER=true` anyone could press the transcript button, and a press queues a file again even after it was transcribed or failed, so one visitor could fill the queue without end. In an open viewer a press on a file that was already transcribed or skipped now returns that result and queues nothing, so an anonymous visitor cannot send a finished file to the transcription server again. Logins keep the press that asks again. Presses are now limited per client: `TRANSCRIPTION_ASK_RATE_LIMIT` (30 per 10 minutes by default). A client is its login session, the proxy user name, or, in an open viewer, the client IP, found as the login rate limit finds it. `TRANSCRIPTION_ASK_MAX_OPEN` (50 by default) caps the pressed files waiting for the backup; past it, presses are refused until a backup run picks some up. The master is exempt from both limits. Only asks from the last 24 hours on downloaded files count, so asks no backup run picks up cannot hold it full for good. Those older asks stay queued and still run when a backup takes them, so while the backup is stopped the waiting asks can grow by up to one cap a day. Pressing a file already queued returns it and counts against neither limit. Both answer 429 with `Retry-After`, the viewer shows the reason, and `0` turns either limit off. See [Environment variables](reference/environment-variables.md#transcription).
- **The browser asks the viewer again before it shows media from its cache.** Originals were sent with `Cache-Control: private` and no lifetime, and thumbnails and avatars with `private, max-age=86400`. Their URLs name the chat and the file, not the session, so after a logout, or after a login lost a chat, the same browser could still show them from its cache without asking: thumbnails and avatars for up to a day, originals for as long as the browser's own guess allowed, which can be weeks for an old file. Every original, thumbnail and avatar is now sent with `private, no-cache` and a validator, and the viewer answers `304 Not Modified` to a session that still passes the checks, so a reuse costs no bandwidth. A session that ended gets 401 and a session that lost the chat gets 404. Originals and thumbnails answer 403 to a login whose downloads are off; avatars stay available to it. Logout, and ending every session including your own, also send `Clear-Site-Data: "cache"`. Copies a browser cached before the upgrade can still be reused until their old lifetime runs out, up to a day for thumbnails and avatars; logging out once over HTTPS clears them. The page now reloads when its session ends, so the next login on the same tab no longer sees the chat that was open, its messages or its media. A chat export is sent with `private, no-store`. See [Media](reference/api.md#media).

## [8.18.0] - 2026-09-30

The viewer looks like Telegram. It follows the system light or dark setting by default, offers twelve themes, folds deleted messages into one line, counts edits and opens their history beside the chat. The archive gets `status` and `merge` commands, a way to end every session, and its own name in Telegram's device list. No migration runs. Docker deployments only need the new pins.

### Added
- **The archive shows under its own name in Telegram's device list.** Every Telegram client the app builds now reports the device `Telegram Archive`, the operating system and the app version, so the entry under Settings, Devices is easy to recognise. `TELEGRAM_DEVICE_MODEL` sets another name per install. Existing logins keep working. ([#500](https://github.com/GeiserX/Telegram-Archive/pull/500))
- **`telegram-archive status`** says whether the archive is healthy without a browser: last run, listener state per Telegram account, media counts and database size. `--json` prints the same payload as the viewer's Archive status plus `healthy` and `problems`, and the exit code is 1 when a run never happened, did not finish or was missed, so cron and monitoring can use it. ([#499](https://github.com/GeiserX/Telegram-Archive/pull/499))
- **End every session.** The master can log out every browser at once from the new **Sessions** tab in Admin settings, for example after a master password change. It ends the sessions of the master login, of every viewer account and of every share token. **End all but this one** keeps the browser you click it in. The same action is `POST /api/admin/sessions/end-all`, with `keep_current` to keep your own session. See [End every session](viewer/access.md#end-every-session). ([#501](https://github.com/GeiserX/Telegram-Archive/pull/501))
- **`telegram-archive merge`** combines two archives that hold different Telegram accounts, on SQLite and PostgreSQL in any combination, on current releases. It copies every account-scoped row under a new account id in one transaction, copies media by content, refuses a schema mismatch or a duplicate Telegram account, and deletes or overwrites nothing. `--dry-run` shows the counts first. The 8.0-only SQL scripts in `scripts/merge/` are removed. ([#502](https://github.com/GeiserX/Telegram-Archive/pull/502))
- **Match system and four new themes.** The theme picker gains Match system, the new default, plus Telegram Day, iOS Night, Minimal and Graphite, for twelve entries: Match system, Telegram Day, Telegram Night, iOS Night, Slate, Minimal, Graphite, AMOLED, Forest, Aubergine, Day and Paper. Telegram Day draws Telegram's line pattern over a green gradient, and iOS Night and Slate draw a dark version of it. The pattern ships with the viewer as a static file. See [Themes and wallpaper](viewer/themes.md).

### Changed
- **An edited message shows how many earlier texts the archive kept, peeks at the last one, and opens its history beside the chat.** The word "edited" in the time row gives way to a pencil and the number of earlier versions kept, and its name says when the last edit was ("Edited at 08:57, 2 earlier versions kept"), so the time beside it reads as the send time it is. Hovering, focusing or long-pressing the pencil shows the text before the last edit with what that edit removed struck through, and **See all 3 versions**. A click opens the edit history as a panel beside the chat on a wide screen, with the message highlighted in the chat, and as a bottom sheet on a phone; the versions run down a timeline ("08:54 Edit 1 · 2 min later"), removed words in a darker neutral that keeps 4.5:1 on every theme. **More actions**, **Edited messages** (the info panel's row on a phone) opens the chat search in an **Edited only** mode. `/api/chats/{ref}/messages` takes `edited_only=true`, a read-only filter that keeps the viewer's chat and account restrictions; a message counts as edited when Telegram marks it or the archive kept an earlier version, and the chat's `edited_messages` figure now counts the same. See [Reactions, edits and deletions](viewer/using-the-viewer.md#reactions-edits-and-deletions).
- **A deleted message folds to one line, and the chat menu lists a chat's deletions.** A deleted message now shows as a red-tinted line in its place, "Deleted photo · 21:59 · Show". **Show** opens it with "Deleted · 21:59" at the head of the bubble, and **Hide** folds it again; a reply quote, a search hit, a link or any other jump opens its target by itself. The time is when the archive noticed the deletion, with the date when that is another day, and the time in the bubble's corner is the send time again. It used to sit next to "deleted", where it read as the deletion time. The red tint is stronger in every theme, and every text keeps 4.5:1 on it. **More actions**, **Deleted messages** opens the chat search in a **Deleted only** mode that lists the chat's deletions, each with **Show in chat**. `/api/chats/{ref}/messages` takes `deleted_only=true`, a read-only filter that keeps the viewer's chat and account restrictions. See [Deleted messages](viewer/using-the-viewer.md#deleted-messages).
- **The viewer follows the system light or dark setting by default.** The new default theme, Match system, shows Telegram Day (a green wallpaper with a line pattern, white and light green bubbles) on a light system and Telegram Night on a dark one, and it switches while the page is open. Browsers that never picked a theme move from Slate to Match system; a saved choice and every `?theme=` link keep working, and `VIEWER_DEFAULT_THEME` can still pin one theme. Slate, Telegram Night, Day and Paper are retuned, every theme keeps text at 4.5:1 or more, message bubbles are opaque everywhere, and the browser bar takes the theme's header colour. Text uses the system font stack, as Telegram's own apps do, and the viewer no longer loads or ships the Inter font. `VIEWER_CHAT_BACKGROUND` now replaces the theme's own wallpaper. The chat info panel counts the deleted and edited messages the archive kept for that chat, and `/api/chats/{ref}/stats` returns them as `deleted_messages` and `edited_messages`. The photo viewer shows the caption and a **Show in chat** button, also for a photo opened from Shared Media (`/api/chats/{ref}/media` items now carry the message's `text`, `is_deleted` and `deleted_at`). See [Themes and wallpaper](viewer/themes.md).
- **Chats read like Telegram.** Bubbles in a run join with tight corners, and the last one carries the tail and the sender's photo. A run ends when the sender changes, at a new day, or after a pause of more than 15 minutes, so it follows the turns of the conversation. The time sits at the end of the last line, photos and albums run to the bubble's edge, and stickers and round videos stand on the wallpaper. Polls show their results as Telegram does, with the vote count on the time's line, and a voice message reads "Voice message" over its duration and size, with its transcript and download buttons side by side. Messages stay in a 760px column on a wide screen. The chat list rows are shorter: a group or a channel shows its kind and member count (`channel · 4,210 subscribers`) and a private chat the person's username, in place of the id. The chat header is one bar with search, shared media and the info panel, the member count, or the kind of chat, under the name, and export and expand-all-transcripts behind a **More actions** menu. Date pills leave out the current year. The pinned bar drops the pinned message's time, folder tabs drop their chat count (it moved to the tooltip) and hide inside Archived Chats, and Shared Media shows denser tiles under one header with its tabs, leaving out an empty tab. The chat's figures moved to the info panel. Photos open from the keyboard, and on a phone the photo viewer moves with a swipe.
- **What only the archive knows looks like part of Telegram.** Each archive fact sits where Telegram puts a similar one, in calm colours, with one icon family (Font Awesome is no longer loaded or shipped) and one way of writing numbers, sizes and times:
    - **A deleted message** keeps its full text under a faint wash of a calm red, never the error colour, with a trash and "deleted" before its time and the deletion's own date in the tooltip. A photo's mark rides its time pill, an album carries one mark, a reply to a deleted message shows a small trash after the name, and the info panel lists the deletion as a fact.
    - **An edit** shows "edited" before the time, with a history mark only when earlier versions can be opened. The edit history labels each version with its time, and its day when the edit came on another day, and opens as a page with a back arrow on a phone.
    - **What changed** takes the chat's place, as Telegram's Recent Actions do, so the chat list stays usable: a line per event over the message drawn as a bubble, a filter for the kinds and the period that the browser remembers, and older entries that load as you scroll. The main menu counts the new ones.
    - **The main menu**, three lines in the sidebar header, gathers the signed-in login and its role, What changed, Statistics, the theme, notifications, and for the master login Archive status and Admin settings. The credit moved to its foot.
    - **The sidebar's status line** says "Live" while the listener runs, "Backing up…" during a run, when the last backup ran, and for the master login a backup that did not finish, which opens Archive status.
    - **Statistics and Archive status** are rows with the full figures: counts with every digit and sizes in KB, MB and GB. Archive status opens with a line that says whether anything needs attention and one that says what runs, then a section per part, with each account named by its label.
    - **Media the archive does not show** keeps its place and shape as a placeholder that says what it is and why: over the download limit, skipped by the media filter, hidden for this login, not downloaded yet, or missing from the archive disk. Its sign sits in a ring, not in Telegram's filled download disc, because nothing downloads from it; only a file missing from the disk turns amber.
    - **Account tags** in the chat list take a colour per account, like Telegram's folder tags, and show only when the login can see more than one Telegram account. A message names its account beside the sender's name, or before the time of an outgoing one, only in a chat that more than one archived account holds or writes in. In any other chat the header names the account, so the bubbles carry no tag.
    - **Transcripts** open under the player with no heading, "1 of 2" at the end of the text steps through versions, and a failure reads in the time colour.
    - **The info panel** writes its facts as Telegram's info page does, with "In the archive", earlier photos that open as a carousel from the avatar, and the ids under **Technical details**. The sender details, the calendar (one click jumps; empty days are grey and still land on the next message; the month's name opens the year's months), the export (From and To open the calendar and the file downloads in place), topics, the pinned bar, Shared Media and Admin settings follow the same look.
    - **Notifications** have a switch in the main menu instead of banners, and a one-time row at the top of the chat list asks first.
- **A second viewer drops ended sessions within 60 seconds.** A viewer checks each session it holds in memory against the database again once a minute. A session ended on one viewer, by the end-all action, by editing an account or by revoking a token, stops working on a second viewer on the same database within that minute. It used to keep working there until a restart or until `AUTH_SESSION_DAYS` ran out. A browser there that only holds a live connection is closed by the sweep every 900 seconds. ([#501](https://github.com/GeiserX/Telegram-Archive/pull/501))

## [8.17.0] - 2026-09-29

Telegram Archive is on PyPI, transcription works with any provider, and the documentation moved to [its own site](https://geiserx.github.io/Archive-TG/). Upgrading runs migration 033 automatically. Docker deployments need no changes, and the old `python -m src` name keeps working.

### Added
- **Install with pip.** `pip install telegram-archive` gives the `telegram-archive` command and `python -m telegram_archive`. The templates, static files and every database migration ship inside the package. ([#492](https://github.com/GeiserX/Telegram-Archive/issues/492))
- **`telegram-archive migrate`** runs `alembic upgrade head` to create or upgrade the database schema. It is meant for pip installs and fresh databases. Run it before the first backup and after each upgrade. The Docker image still migrates on start and still detects older schemas.
- **A small Python API.** `from telegram_archive import Config, TelegramBackup, run_backup`, then `asyncio.run(run_backup(Config()))` runs one backup of every configured account. The names load lazily, so the viewer image, which has no telethon, can still import the package.
- **Transcription with any provider.** `TRANSCRIPTION_PROVIDER` picks akou, any OpenAI-compatible endpoint, Deepgram, AssemblyAI or ElevenLabs. The default, `auto`, behaves as before. `TRANSCRIPTION_MODEL` replaces the fixed `whisper-1` model name, and `TRANSCRIPTION_HOTWORDS` now fills the prompt field. ([#489](https://github.com/GeiserX/Telegram-Archive/pull/489))
- **A documentation site** at [geiserx.github.io/Archive-TG](https://geiserx.github.io/Archive-TG/), written from the code: every setting with its default, every command, the viewer, upgrading and troubleshooting. The README is now a short overview. ([#494](https://github.com/GeiserX/Telegram-Archive/pull/494), [#495](https://github.com/GeiserX/Telegram-Archive/pull/495))
- **PyPI publishing.** Each release tag builds the package, checks that the tag matches the version, and uploads it with PyPI trusted publishing. A new Package check builds and installs the wheel on every pull request.

### Changed
- **The code moved from `src/` to `telegram_archive/`.** Both images keep a small `src` package, so compose files that run `python -m src schedule`, `python -m src auth` or `uvicorn src.web.main:app` keep working and run the same code. The old name prints a one-line notice at start. Switch to `python -m telegram_archive` and `telegram_archive.web.main:app` when convenient. The images' default commands and [`docker-compose.yml`](../docker-compose.yml) use the new name.
- **The viewer wallpaper has a new mount path**, `/app/telegram_archive/web/static/<file>`. The old path, `/app/src/web/static/<file>`, is a link to it in the viewer image, so an existing mount keeps working.
- **The migrations moved into the package.** From a checkout, run `alembic -c telegram_archive/alembic.ini ...`. Inside the backup container a bare `alembic ...` still works.
- **The Docker examples use the new name.** The compose file, `init_auth.sh`, `init_auth.bat` and `.env.example` run `python -m telegram_archive` and mount the wallpaper at the new path.
- **A misconfigured transcription server no longer uses up voice notes.** A refusal about the server's setup (401, 402, 403, 429, and 404 on the direct path) keeps the file queued and ends the run. Two refused files with nothing answered end the run with a warning to check the model and language. A 413 affects only its own file, which is sent once more as its audio track. ([#489](https://github.com/GeiserX/Telegram-Archive/pull/489))
- **Each transcript records the options it was made with**, and an answer made with another provider, model, language hint, hotword list or preset is never reused for a new request. Migration 033 adds the column. ([#489](https://github.com/GeiserX/Telegram-Archive/pull/489))

### Fixed
- **More of each transcription answer is read.** Word timings nested under segments (whisper.cpp), a segment's speaker id (Mistral), the detected language confidence, and ElevenLabs' three-letter language codes and audio duration. ([#489](https://github.com/GeiserX/Telegram-Archive/pull/489))

## [8.16.1] - 2026-09-26

Three fixes to transcription from a real diarization test against akou. Upgrading needs no manual steps and no migration.

### Fixed
- **A diarized request no longer gets an old answer without speakers.** The key the archive sends with each akou job covered only the audio, so audio sent again with diarization on, another preset or another language hint got akou's earlier job back, stored as if it had speakers. The key now names those options too, and an answer made with other options than asked is stored as failed and retried instead of kept. Transcripts that 8.16.0 stored as diarized without any speaker stay as they are, but are no longer reused for other files. ([#490](https://github.com/GeiserX/Telegram-Archive/pull/490))
- **A one-speaker note no longer shows a fake "Speaker 2".** akou marks a piece it could not place with any speaker as `s?`; the bubble now joins that piece to the turn around it instead of counting it as another speaker. ([#490](https://github.com/GeiserX/Telegram-Archive/pull/490))
- **A voice note forwarded within one account gets speakers too.** It used to reuse the account's earlier transcript even when that one was made without diarization or by another server. It now reuses it only when it matches, as across accounts, and is sent otherwise. ([#490](https://github.com/GeiserX/Telegram-Archive/pull/490))

## [8.16.0] - 2026-09-26

Voice messages can now be read and searched. The archive sends audio to a transcription server, [akou](https://github.com/GeiserX/akou) or any OpenAI-compatible one, keeps the text beside the audio, and shows it in the bubble behind a button like Telegram's own apps.

### Added
- **Automatic voice transcription.** With `TRANSCRIPTION_URL` pointing at a server, every voice message is transcribed on its own, and the text appears under the waveform behind a →A button, with the engine, model, language and date under it. The backup sends new and older audio after its media sweeps, and the listener sends a downloaded voice message at once. Until a server is set, the only visible effect is a banner pointing at akou. ([#484](https://github.com/GeiserX/Telegram-Archive/pull/484))
- **Every file with sound can be transcribed.** Round videos, videos, audio files, and audio or video sent as a document get the same button, and a press transcribes that one file. `TRANSCRIPTION_TYPES` lists the types transcribed ahead of time; the default is `voice`, like Telegram's apps. Files with no audio track are skipped before any upload, and a video uploads only its audio track, under `TRANSCRIPTION_MAX_UPLOAD_MB`. ([#485](https://github.com/GeiserX/Telegram-Archive/pull/485))
- **Search by what was said.** Chat search and global search find a message by its transcript and open the bubble on the match. Transcripts also appear in the message API, both exports, the changes feed and the gallery's voice tab. ([#484](https://github.com/GeiserX/Telegram-Archive/pull/484))
- **akou's job API with a signed callback.** With akou, the backup submits a job keyed by the audio's hash and collects the result by a [Standard Webhooks](https://www.standardwebhooks.com/) callback to the viewer (`TRANSCRIPTION_CALLBACK_URL`, `TRANSCRIPTION_WEBHOOK_SECRET`), by akou's event feed, or by polling, so an archive akou cannot reach still gets every transcript. ([#484](https://github.com/GeiserX/Telegram-Archive/pull/484))
- **Priority chats, one transcription per audio, and speaker labels.** `TRANSCRIPTION_PRIORITY_CHAT_IDS` sends the listed chats first. The same audio held by another media or another account is copied from its finished transcript instead of being sent again. `TRANSCRIPTION_DIARIZE` asks akou to label speakers, and the bubble then shows who said what. It is off by default and always sent, so the archive's setting wins over any default in akou. ([#486](https://github.com/GeiserX/Telegram-Archive/pull/486), [#488](https://github.com/GeiserX/Telegram-Archive/pull/488))

### Changed
- **Moving from SQLite to PostgreSQL copies transcripts.** ([#484](https://github.com/GeiserX/Telegram-Archive/pull/484))
- **Logins with downloads disabled see no transcript text,** since the text is the audio's content. ([#484](https://github.com/GeiserX/Telegram-Archive/pull/484))

### What this release deletes, overwrites and forgets
Transcripts are append-only rows (migration 032): a retranscription adds a row. They are removed only together with their media, on the removal paths an operator already turns on by setting (`DELETION_MODE=hard`, `EXCLUDE_DELETE_EXISTING`, `SKIP_MEDIA_DELETE_EXISTING`, `YOUTUBE_VIDEOS_DELETE_EXISTING`). The archive keeps only the error code of a failed server answer, not its message.

Upgrading runs migration 032 automatically. Nothing changes until `TRANSCRIPTION_URL` is set; set `TRANSCRIPTION_ENABLED=false` to hide the banner. See [docs/TRANSCRIPTION.md](TRANSCRIPTION.md).

## [8.15.1] - 2026-09-24

Two viewer corrections to 8.15.0.

### Fixed
- **A removed profile photo is no longer shown in the chat list.** The chat list, the chat header and search results still rendered an avatar for a chat whose photo this account had seen removed, while the image itself answered 404. Each row now checks its recorded photo against the photo history, in one query per page, and a seen removal shows no avatar. A chat that was never recorded keeps the newest file, and a failing lookup falls back to it. ([#481](https://github.com/GeiserX/Telegram-Archive/pull/481))
- **A login without download rights no longer reads "Will download on next backup" for archived files.** The placeholder now says the file is not available for this login. A file the backup declined still shows its reason. ([#481](https://github.com/GeiserX/Telegram-Archive/pull/481))

Upgrading needs no manual steps and no migration.

## [8.15.0] - 2026-09-24

Deletion is now opt-in: nothing the archive captured is removed unless a setting says so. Profile photo sightings are kept, and the viewer stops promising downloads it will never make.

### Changed
- **`DELETION_MODE` defaults to `soft`.** With deletion handling on, a message deleted on Telegram is kept and marked deleted, together with its edit history, media rows and reactions. Removing it from the archive needs `DELETION_MODE=hard` set explicitly, and `docker-compose.yml` no longer passes `hard` by default. A deployment that relied on hard deletion must set it. ([#477](https://github.com/GeiserX/Telegram-Archive/pull/477))
- **Excluded chats keep what was archived.** A chat matched by any `*_EXCLUDE_CHAT_IDS` list used to have its rows, media folder and avatar files deleted on the next run, with no flag and no warning. It is now skipped and kept unless `EXCLUDE_DELETE_EXISTING=true`, which cannot be undone; the run logs only how many chats it kept. ([#477](https://github.com/GeiserX/Telegram-Archive/pull/477))

### Added
- **Profile photo history.** Each account's sightings of a chat's profile photo are kept in an append-only table (migration 031): a new row whenever the photo changes, a row with no id when it is removed, and one seeded row per chat that already had a recorded photo. The chat info panel shows a Previous photos strip from the avatar files the archive already keeps, and a photo can be requested by id only if that account recorded it. A photo this account saw removed no longer shows another account's newest file. ([#479](https://github.com/GeiserX/Telegram-Archive/pull/479))

### Fixed
- **Media skip reasons cover the remaining shapes.** A document row with only a name or only a MIME type was neither retried nor marked; rows in `SKIP_MEDIA_CHAT_IDS` chats counted as pending; a stale reason survived on a downloaded row. All three now resolve on the next retry pass, the gallery never lists a skipped row, and the helper scripts print the startup summary again. ([#478](https://github.com/GeiserX/Telegram-Archive/pull/478))
- **Statistics.** A storage total under half a MiB read "0 MiB" next to a non-zero file count and now reads "<1 MiB"; the statistics job scans the media table once instead of three times; a cached blob carrying only half of the per-chat media breakdown hides both media figures for a restricted viewer. ([#476](https://github.com/GeiserX/Telegram-Archive/pull/476))

Upgrading: migration 031 runs on the backup's first start and is safe to re-run; upgrade both images together. If your deployment depends on hard deletion or on the exclusion purge, set `DELETION_MODE=hard` or `EXCLUDE_DELETE_EXISTING=true` before upgrading.

## [8.14.0] - 2026-09-24

Messages written in Telegram's Rich Text Editor are archived instead of stored empty, each account sees the profile photo it saw, the viewer says why a file was not downloaded, and the archive no longer deletes media by default.

### Added
- **Messages composed in Telegram's Rich Text Editor are archived.** Telegram sends those with an empty wire text and the content as a block tree, which the archive never read, so every such message was stored as an empty row with nothing to search. The block tree is now rendered into the same text and formatting entities every other message uses: headings become bold, quotes become quote blocks, code becomes code blocks, lists get bullets, numbers and checkboxes, tables become pipe-separated rows, and embedded media leaves a marker with its caption. The tree itself is kept in `raw_data["rich_message"]`, and an edit replaces it together with the text. Needs Telethon 1.44.0 or newer, which the images carry. ([#470](https://github.com/GeiserX/Telegram-Archive/issues/470), [#471](https://github.com/GeiserX/Telegram-Archive/pull/471))
- **The viewer says why a media file is not downloaded.** A file over `MAX_MEDIA_SIZE_MB` or one the media-type whitelist declined used to read "Will download on next backup" and count as pending in the Archive Status panel, although no run would ever fetch it. The backup now records the reason on the row (`media.skip_reason`, migration 030), re-derives it from the live settings on every retry pass so relaxing a cap or a filter clears it, and the viewer shows "larger than the size limit" or "excluded by the media filter" and counts those rows as skipped by settings. ([#465](https://github.com/GeiserX/Telegram-Archive/issues/465), [#474](https://github.com/GeiserX/Telegram-Archive/pull/474))
- **Each account sees the profile photo it saw.** Avatar files are shared by every account and the viewer served whichever was newest, so a photo one account set for a contact replaced the other account's view of the same person. The backup records the photo id each account sees (`chats.avatar_photo_id`, migration 029) and the viewer serves that file first. Every photo file stays on disk as before. Contributed by [@jordanfelle](https://github.com/jordanfelle) in [#469](https://github.com/GeiserX/Telegram-Archive/pull/469).
- **A restricted viewer reads its own media and storage figures.** A login limited to some accounts or chats had media count and storage removed from its statistics and the popup showed 0 files / 0 MiB. The statistics job now stores downloaded media count and bytes per account and chat, the popup sums them over the chats that login can see, and hides the two rows until the first calculation after the upgrade instead of showing zeros. Contributed by [@jordanfelle](https://github.com/jordanfelle) in [#473](https://github.com/GeiserX/Telegram-Archive/pull/473).

### Changed
- **`SKIP_MEDIA_DELETE_EXISTING` now defaults to `false`.** Listing a chat in `SKIP_MEDIA_CHAT_IDS` stops new downloads; it no longer also deletes what was already archived unless you set the flag. An install that relied on the old default keeps the media of skipped chats from now on; set the flag to `true` to keep deleting. When it does delete on a deduplicated archive, only the chat folder's links go and the log says the shared files behind them stay. ([#444](https://github.com/GeiserX/Telegram-Archive/issues/444))
- **The startup summary reaches the log.** The lines that describe the active filters, listener flags and the privacy and webhook warnings were emitted before logging was configured and never appeared in a container's log. ([#445](https://github.com/GeiserX/Telegram-Archive/issues/445))

### Docs
- A design for an experimental SpacetimeDB deployment mode, parked until the self-hosted server keeps tables on disk ([#468](https://github.com/GeiserX/Telegram-Archive/pull/468)), and the archive principle the project reviews changes against: nothing captured is deleted or overwritten ([#472](https://github.com/GeiserX/Telegram-Archive/pull/472)).

Upgrading needs no manual steps: migrations 029 and 030 run on the backup's first start and are safe to re-run. Upgrade both images together; the viewer's chat and media views answer errors for the seconds the backup takes to migrate.

## [8.13.0] - 2026-09-21

A whitelist for which media is downloaded, and a viewer restricted to one account now reads statistics that count only that account.

### Added
- **`DOWNLOAD_MEDIA_TYPES` and `DOWNLOAD_DOCUMENT_MIME_TYPES` choose which media is fetched.** Both are empty by default, which downloads everything as before. The first is a whitelist of media types (`photo`, `video`, `video_note`, `animation`, `voice`, `audio`, `sticker`, `document`, `webpage`). The second narrows `document` to the MIME types it names, matched exactly or by the filename extension the system MIME database derives from them, so a PDF that Telegram labels `application/octet-stream` but names `report.pdf` still counts. Filtered media is recorded with its name, MIME and size; only the file stays on Telegram, and relaxing the filter later fetches it on the next retry pass. A value that can never match, such as `image/*` or a bare `pdf`, is rejected at startup rather than matching nothing. Polls and contacts carry no file and are always recorded. The filter is applied inside the pending-media query, so filtered rows cannot fill the retry batch ahead of genuine failures. An archive captured before 8.5.0 typed round videos as `video`; run `reclassify-round-videos` once before relying on `video_note` here. Contributed by [@i2z1](https://github.com/i2z1) in [#463](https://github.com/GeiserX/Telegram-Archive/pull/463).

### Fixed
- **A viewer restricted to one account reads only that account's statistics.** The per-chat message counts behind `/api/stats` were keyed by chat id alone, so a restricted login's chat and message totals included the other account's messages in every shared chat, and for a one-to-one chat, whose id is the other party's user id, the sum of two unrelated conversations. Counts are now keyed by account and chat. A statistics blob written by an earlier version cannot say which account a count belongs to, so until the next daily calculation, or a `POST /api/stats/refresh`, a restricted viewer reads zeros rather than the other account's numbers. The archive-wide totals an unrestricted login sees are unchanged. The per-chat map itself, which nothing in the viewer read, is no longer returned.
- **A folder's chat count and its rows belong to one account.** The count credited a folder with the other account's membership rows, and a restricted viewer could be handed another account's folder with its title. Each row now counts its own account's members, and a folder with no visible chats is dropped as before.

## [8.12.1] - 2026-09-20

Corrections to the several-accounts viewer that 8.12.0 introduced.

### Fixed
- **The What changed feed lists an event in a shared chat once.** An edit or deletion in a channel or group that several entitled accounts hold was listed once per account. The feed now removes duplicate events rather than hiding a copy of the chat, because an event exists only in the copy that was listening when it happened: one captured by a single account is still listed. A message edited twice stays two entries.
- **A message from any of your archived accounts reads as yours.** In a chat shown through one account's copy, another entitled account's message sat on the left with an avatar and the sender's full name. It now sits on the right in the outgoing style with only the account chip. A viewer not entitled to that account still sees an ordinary participant, and a single-account install renders exactly as before.
- **The message info panel names the sending account** where it said "You", which with several accounts did not say which.
- **A share token no longer learns from a message that another account exists.** The sending account is reported only for accounts holding chats the token's grant reaches.
- **Account chips in the chat header are hidden on narrow screens**, where they were cut to one letter each. The chat list and the info panel still show them.

## [8.12.0] - 2026-09-20

An archive holding more than one account now says which account each chat and each of your own messages belongs to, and lists a channel or group that several accounts hold once.

### Added
- **Account chips in the viewer.** With more than one account configured, every chat in the list, the open chat's header and the info panel name the account the chat was archived under: the `TG_ACCOUNT_<N>_LABEL` text, or `account <N>` when no label is set. A single-account install renders nothing new.
- **Shared channels and groups are listed once.** A channel, group or supergroup that several accounts hold appears as one row tagged with every account holding it, addressed through the lowest-numbered one. Cross-chat search and tag search follow the same rule. Private chats are never merged: a one-to-one chat is keyed by the other person's user id, so two accounts' rows can share an id while holding different conversations.
- **Your own accounts' messages say which account sent them.** In a chat shown through one account's copy, each run of messages from an archived account carries that account's label, outgoing ones included. The label is derived on the server and the Telegram user id behind it never reaches the browser.
- **An editor for a viewer's accounts.** Admin Settings → Viewer Accounts grants accounts to a viewer: "All accounts" is the unrestricted grant, any selection is the explicit list. Folding follows each viewer's entitlement, so a viewer restricted to one account sees exactly what it saw before.

### Fixed
- **The archived badge and the archived list now agree.** The badge counted rows with a shortcut the list did not use.
- **The chat list has a total order again.** Since 8.0 two accounts' copies of a chat could tie on date and id, so pages could repeat or skip a row; the account is now the last tiebreaker.
- **A share token no longer learns the labels of accounts it cannot see.** `/api/accounts` is narrowed by the token's chat grant as well as by account.
- **Admin chat pickers and account chips use unique keys.** Rows keyed on a chat id, which repeats across accounts, could be reused for the wrong chat.

## [8.11.3] - 2026-09-18

One dependency update, closing two security advisories.

### Changed
- **anyio 4.13.0 to 4.14.2.** Two advisories were raised against the version this project shipped. The critical one (CVE-2026-63374) lets a TLS connection to an internationalized domain name accept a certificate issued for an older encoding of that name, so a connection an attacker has already redirected can be made to validate. It reaches this project only through the event webhook, which is off by default and is the one feature that sends over this library. An archive that turns the webhook on and points it at an `https://` address whose hostname contains non-ASCII characters is in scope; a plain `http://` target or an ASCII hostname is not. The second advisory (CVE-2026-64847) deadlocks a worker in anyio's process pool, which nothing in either image uses. Updated so the published images carry no open advisory.

## [8.11.2] - 2026-09-18

One dependency update, closing two security advisories.

### Changed
- **soupsieve 2.8.4 to 2.9.** The CSS selector engine behind the Telegram Desktop HTML import had two polynomial-time regex slowdowns (CVE-2026-85999, CVE-2026-86000) in its selector parser. They trigger on the selector text, and every selector this project uses is a fixed string, so no export file could reach them. The viewer image never ships this library. Updated anyway to keep the backup image free of open advisories.

## [8.11.1] - 2026-09-15

Dependency updates, the Telegram library among them.

### Changed

- **Telethon 1.44 to 1.45.** It speaks Telegram's layer 229, adds basic support for the new Community chat type, fixes two reconnect paths that could leave a disconnected client still retrying, and corrects the order in which a session file's last two columns are read. That read fix changes nothing for sessions written by earlier versions, where both of those columns are empty. Checked against live Telegram before release: an existing session connects with no re-authentication, a full backup cycle completes, and the real-time listener tracks its chats.
- **psycopg2-binary 2.9.12 to 2.9.13**, and the linter **ruff 0.16.6 to 0.16.7** (development only).

## [8.11.0] - 2026-09-14

A Telegram folder can now decide which chats get backed up, and thumbnails hold their size limit for JPEGs too.

### Added

- **A Telegram folder can drive the backup.** `GLOBAL_INCLUDE_FOLDER_IDS`, `PRIVATE_INCLUDE_FOLDER_IDS`, `GROUPS_INCLUDE_FOLDER_IDS` and `CHANNELS_INCLUDE_FOLDER_IDS` take folder ids. Each scheduled backup reads those folders' current chats from Telegram before it starts, one request per account, so adding a chat to the folder in any Telegram app brings it into the next run and removing it leaves it out. A folder behaves like the matching `*_INCLUDE_CHAT_IDS` list and adds to it: once either is set, only the chats they name are backed up for that chat type, or for every type with `GLOBAL_`. A folder that has not been read yet admits nothing, so a failed first lookup never widens the backup to every chat, and a failed later refresh keeps the chats it last read. Whitelist mode (`CHAT_IDS`) ignores all four. Contributed by [@jordanfelle](https://github.com/jordanfelle) in [#448](https://github.com/GeiserX/Telegram-Archive/pull/448).

### Fixed

- **Thumbnails hold their 25 MP limit for JPEGs too.** Thumbnail generation refuses any image above 25 megapixels, but JPEGs got past that check. The viewer measured a JPEG only after asking Pillow for a reduced decode, which changes the size it reports, and the backup's thumbnail pre-generation skipped the check for JPEGs altogether. A progressive JPEG still decodes at full size, so one file declaring a very large image could cost hundreds of megabytes of memory for a single thumbnail. Both now check the size the file declares before anything is decoded. ([#450](https://github.com/GeiserX/Telegram-Archive/pull/450))

### Note

Folder ids belong to one Telegram account, because every account numbers its folders separately. With several accounts, set the variables per account, as `TG_ACCOUNT_<N>_GROUPS_INCLUDE_FOLDER_IDS` and so on. An unprefixed folder variable that two or more accounts would inherit is refused at startup, with an error naming the per-account form to use. To find a folder's id, run `SELECT account_id, id, title FROM chat_folders;` on the archive database.

A JPEG sent as a file that declares more than 25 MP now gets no thumbnail. The message info panel shows the original file instead, and the media gallery shows an image icon. Photos are unaffected, since Telegram shrinks them to at most 2560 pixels on a side, and thumbnails already in the cache keep being served.

## [8.10.1] - 2026-09-13

The media retry stops wasting its turns, and voice notes stop appearing twice.

### Fixed

- **Chats in `SKIP_MEDIA_CHAT_IDS` no longer crowd out the downloads that can happen.** The retry of failed downloads takes up to 1,000 pending files per run, and it used to pick them before leaving out skipped chats. A skipped chat with more pending files than that filled the whole batch, so everything else waited, run after run. Skipped chats are now left out first. Their files stay pending, so taking a chat off the list makes them eligible again. Contributed by [@WalterLederer](https://github.com/WalterLederer) in [#442](https://github.com/GeiserX/Telegram-Archive/pull/442).
- **The retry no longer reports a download that never happened.** Archives built by earlier versions can hold two records for one message's file, one downloaded and one still pending. The retry took the downloaded twin as its own success, so the pending one was requested from Telegram on every run, never reached `MEDIA_MAX_DOWNLOAD_ATTEMPTS`, and the log claimed a download each time. The leftover record is now removed instead. ([#446](https://github.com/GeiserX/Telegram-Archive/pull/446))
- **A voice note recorded twice shows once.** Some older archives hold the same voice note both as a voice message and as an audio file. The Voice tab lists both kinds, so each such note appeared as two tiles and counted twice in the tab's number, and the chat played it with the music player. Each backup run now removes the audio record wherever a downloaded voice record names the same file. Only the database record goes; the file stays. ([#446](https://github.com/GeiserX/Telegram-Archive/pull/446))

### Note

A viewer tab left open across the upgrade may still point at the removed audio records for those voice notes. Reload the page.

## [8.10.0] - 2026-09-11

A YouTube link stops costing you the video behind it, and the backup log can name the chat it is working on.

### Added

- **`DOWNLOAD_YOUTUBE_VIDEOS` decides whether a YouTube link brings its video with it. Off by default, which is a change.** Telegram attaches the playable file to its own link preview, so one posted YouTube link used to archive tens of megabytes of video that still lives at the URL. There is no downloader in this project and nothing here fetches a URL; the file arrives as part of the message, and now it is declined. The message, its text, the link and the preview card are archived exactly as before — only the video file is left behind. Set it to `true` to keep the old behaviour. Reported by [@dasbntn785](https://github.com/dasbntn785) in [#440](https://github.com/GeiserX/Telegram-Archive/issues/440).
- **`YOUTUBE_VIDEOS_DELETE_EXISTING` removes the ones an earlier run already downloaded.** Also off by default, because the flag above is off by default: upgrading must never delete anything on its own. Turn it on once and the next backup reclaims the space, including the deduplicated copy in the shared store — a single file can sit behind many chats, so deleting only the chat folder's entry would have freed nothing. It cannot be undone: re-enabling the download does not fetch them back, since the sweep only looks at new messages.
- **`LOG_CHAT_TITLES` names the chat on the two per-chat progress lines**, so `[27/27] Backing up` becomes `[27/27] Backing up: "My Group"` and a stalled run tells you where it stalled. Off by default. Chat ids are still never logged, a one-to-one chat is named by kind only (`private chat`) and never by the person, and a title is sanitised before it reaches the log so a chosen chat name cannot forge a log line. Requested by [@WalterLederer](https://github.com/WalterLederer) in [#439](https://github.com/GeiserX/Telegram-Archive/issues/439).

### Note

The thumbnail is not the video. A link preview carries either a card picture, tens of kilobytes, or the file itself. Only the file is declined, so a gated archive still renders its cards. On the archive this was measured against, YouTube previews were 14 thumbnails totalling 1.5 MB and 3 videos totalling 162 MB.

Other sites are unaffected: this release gates YouTube only. If you want the same for Vimeo, Twitch or anywhere else, open an issue saying which.

## [8.9.2] - 2026-09-08

### Fixed

- **A file the viewer cannot make a thumbnail for now shows its own icon instead of a broken picture.** Some videos cannot be decoded, or take longer than the viewer is willing to wait, and the shared media grid painted the browser's broken-image glyph and the file name across the tile. The tile already has a picture for that case, a play symbol for video and a picture symbol for anything else, and that is what it shows now. The grid forgets these when you switch tab or chat, so a file that failed once is tried again the next time you look.

## [8.9.1] - 2026-09-08

The shared media grid stops flooding the viewer.

### Fixed

- **Opening shared media no longer knocks out the rest of the viewer.** A tile in that grid does not fetch a picture, it asks the viewer to make one, and for a video that means running ffmpeg. Fifty tiles asked at once, so on a chat with thousands of photos and videos the requests behind them, including the message list and the gallery's own file list, waited half a minute and were dropped: the pane then showed "Failed to load media" over an empty grid while the tab still counted the files. Tiles are now admitted a few at a time in the order they appear, and each one that finishes lets the next start, so the grid fills steadily instead of all at once.
- **A tile that never answers no longer blocks the ones behind it.** If an image neither loads nor fails, its place is released after twenty seconds.

### Note

If your viewer mounts the archive read-only, set `THUMBNAIL_CACHE_DIR` to a writable volume. Without it the cache falls back to a directory inside the container, which is discarded whenever the container is recreated, so the first gallery after every update pays to generate everything again.

## [8.9.0] - 2026-09-08

A chat info panel in the viewer, the way the apps have one.

### Added

- **A chat info panel, like the apps' right-hand column.** The info button in the chat header opens a panel with the chat's avatar, name, member count or kind, description and username, the shared-media rows, the open topic in a forum, and the details of whichever message you click: who sent it, when it was sent and edited (with a link to its versions), what it replies to (click to jump there), where it was forwarded from, its ids, and every file it carries with a preview, size, dimensions and the path it is archived under, with buttons to copy that path or download the file. The arrow keys walk from message to message while the panel is open and Escape closes it. On a phone the panel opens as a page, as the apps do. Contributed by [@WalterLederer](https://github.com/WalterLederer) in [#433](https://github.com/GeiserX/Telegram-Archive/pull/433).
- **Both side panes can be resized.** Drag the edge of the chat list or of the info panel, or focus the edge and use the arrow keys. The widths are remembered per browser, so the chat list is now a remembered width rather than a fluid quarter of the window (it starts at that quarter until you drag it), and the messages keep a readable minimum width whatever you do to the panes or the window.
- **`DOWNLOAD_CHAT_DESCRIPTION` fetches each chat's description** (a group or channel's about text, a user's bio) and, for channels and supergroups, the member count the dialog list never carries, so the info panel can show them. Off by default, since it costs one extra request per chat per run.
- **`MEDIA_OPEN_CMD` and `MEDIA_OPEN_PATH_CMD` add Open and Show in folder buttons** to the info panel's files, for a viewer that runs on the machine you sit at. Each runs the command you wrote, with the file's path filled in, on that machine. A container has no desktop, so in Docker they stay off. Master account only, and a button exists only when its command is set.
- Dependency updates: `alembic` 1.19.2, `pywebpush` 2.5.0 and `ruff` 0.16.6, with the pre-commit ruff pin brought in step. ([#434](https://github.com/GeiserX/Telegram-Archive/pull/434))

### Note

The contributed Open buttons fell back to the operating system's own opener when no command was configured. That fallback is gone. Inside the viewer container it could do nothing, and on a native run it would have handed whatever a sender uploaded to `os.startfile`, `open` or `xdg-open`. A button now exists only for a command the operator wrote.

## [8.8.0] - 2026-09-04

An optional wallpaper behind the messages.

### Added

- **`VIEWER_CHAT_BACKGROUND` puts a picture behind the conversation**, the way the apps let you set a chat background. Name a file the viewer serves from `/static` and mount it into the container; leave it unset and the viewer looks exactly as it does today. While it is on, the message bubbles turn opaque, because the themes draw them translucent over a flat colour and a photo behind running text is not readable, and the image is tinted with the palette's own background colour, so one picture works under a light and a dark theme instead of only one of them. Contributed by [@WalterLederer](https://github.com/WalterLederer) in [#432](https://github.com/GeiserX/Telegram-Archive/pull/432).

### Note

The file name is validated as a bare name, so it cannot address anything outside the static directory or add declarations to the stylesheet it is baked into. A name that does not resolve simply leaves the pane plain.

## [8.7.0] - 2026-09-04

Search results are emphasised inside the message, not only in the sidebar.

### Added

- **Matches are marked inside the message.** Opening a search result already jumped to the message and flashed it; the words that matched are now emphasised in the message itself, so a hit in a long message no longer has to be hunted for. The in-chat filter does the same for every row it shows, on each page the scroll loads. The marks end when their search does, and they survive the three-second refresh and a newly loaded page. Contributed by [@WalterLederer](https://github.com/WalterLederer) in [#431](https://github.com/GeiserX/Telegram-Archive/pull/431).

### Fixed

- **Search emphasis follows the rule the search itself used.** The sidebar preview marked whole words that start with any word of the query, which is what the archive matches on, but nothing else did. Matching now runs through one rule everywhere, so a two-word query emphasises both words wherever they appear, a prefix emphasises the whole word it found, and a query is no longer emphasised inside an unrelated word that was never a match.
- **Accented words are emphasised.** On SQLite, the archive folds accents when it searches: a search for `mas` finds a message reading "más". The preview and the message showed that hit with nothing emphasised at all. Both fold accents now, which also fixes the sidebar preview shipped in 8.6.0.
- **A word split by formatting is emphasised.** A word written half in bold, or inside a link, is one word to the archive and several pieces to the browser, so it was matched by the search and then emphasised nowhere.

### Note

No database change, and no change to what the search finds — only to what is emphasised once it has found it. The viewer half takes effect as soon as you pull the viewer image.

## [8.6.0] - 2026-09-03

Search finds messages across the whole archive, from the one field the sidebar already had.

### Added

- **Global message search.** The sidebar's search field now looks for message text across every chat you can see, not only chat names. Results come in two sections, Chats then Messages, the way the official clients show them: each message hit carries the chat's avatar and name, the sender, the matched words emphasised in a snippet windowed on the first match, the topic for forum hits, and the list loads more as it is scrolled. Arrow keys move through the hits, Enter opens one and Esc clears the field. Opening a hit lands on the message inside its chat and topic, with the results kept in the sidebar. Contributed by [@WalterLederer](https://github.com/WalterLederer) in [#429](https://github.com/GeiserX/Telegram-Archive/pull/429).
- **`GET /api/search/messages` and `GET /api/chats/{ref}`.** The search route answers word-prefix matches newest first, scoped in SQL by the same entitlements as the chat list, and pages by offset up to 5,000 hits. The chat route resolves one chat by its opaque ref, which is how deep links now reach chats beyond the sidebar's first page.

### Fixed

- **Search stays fast on any archive.** On PostgreSQL the planner cannot see how selective a word-prefix term is, so it walked the whole date index for rare or absent words: 2 to 9 seconds on a large archive. The search now counts hits through the index first, capped, and takes the path that is bounded for that answer, so common, rare and absent words all answer in under 100 ms there. SQLite reads the sorted hit set directly.
- **A deep link with no message id opens the chat, and a failed jump no longer leaves an empty pane.** The jump-to-message path skips the chat's normal first page because the window around the message replaces it; that skip now happens only when there is a message to jump to, and when the window cannot be loaded the chat falls back to its newest page. The playbar's jump to the playing track had the same race as notification links and gets the same fix.
- **Deep links reach every chat.** A notification or shared link into a chat outside the sidebar's first thousand said "Could not open that chat". Chats resolve by ref now.
- **Light themes: text on solid accent buttons and tabs is white in all thirteen places, not two.** Only the active folder tab had been fixed for Day and Paper; the other controls kept dark text on the blue.

### Note

No database change. The viewer half takes effect as soon as you pull the viewer image; the backup image carries no behaviour change.

## [8.5.0] - 2026-08-30

Round videos are circles, and media brought in from a Telegram Desktop export works like every other file.

### Added

- **Round videos are recognised and shown as circles.** Telegram's circular video messages were archived as ordinary videos, because neither the scheduled backup nor the live listener ever looked at the flag that marks one. They are now typed `video_note`, and the viewer plays them in place as a circle that autoplays while it is on screen, the way every official client does. Click one to toggle its sound. Archives built from a Telegram Desktop export already held round videos under this type and showed them as a grey file row; those are fixed by the same change, with no re-import needed.
- **`reclassify-round-videos` corrects archives captured before this release.** Round videos already in an archive are still typed as ordinary videos, and roundness is not recoverable from the stored file. The command asks Telegram which messages are round (a server-side filtered search, so a chat with none costs a single request) and corrects those rows in place. Nothing is downloaded, re-keyed or deleted. Run it with the viewer idle: a tab left open holds the old media URLs and will say "Media not found" for a re-typed video until it is reloaded.
- **One media classifier instead of two.** The backup and the listener each carried their own copy of the rules that decide what a piece of media is, which is how round videos ended up unimplemented in both at once. There is now one, and a test fails if it is ever forked again.

### Fixed

- **A media row is identified by its message, not by a string that spells its type.** `Media.id` was minted on every capture from the chat, message and type, so it cached a judgement and was then used as the row's identity. When the judgement changed the backup stopped talking about the row it already had: it inserted a second row, and left the first marked not-downloaded with its retry counter untouched, so that row was re-requested from Telegram on every cycle and could never reach the attempt cap. The id is now an opaque token a row keeps for life, and only the type is corrected.
- **A corrupted imported file is no longer deleted without a replacement.** With `VERIFY_MEDIA=true`, verification moved a suspect file aside, asked the backup to fetch a replacement, and got back a record claiming success that had never looked at the disk. It then deleted the file it had moved aside. For media imported from a Telegram Desktop export, which Telegram cannot re-serve, that was the only copy. Reuse is now decided by the file actually being there.
- **Imported media plays again in the viewer.** A file ingested from a Telegram Desktop HTML/JSON export was on disk, marked downloaded, and still showed as "Media not found" in the message list, in the gallery and on the download button. The viewer worked out a file's URL by slicing the chat id off the front of its database key. That fits the key the API sweep writes and not the one the importer writes. It now builds the URL from the message and type the row actually carries, and looks the row up by those columns, so the spelling of the key stops mattering. Two smaller symptoms of the same cause go with it: the gallery's "load more" stopped dead at the first imported item, and imported round videos appeared under no gallery tab at all. Reported by [@WalterLederer](https://github.com/WalterLederer) in [#423](https://github.com/GeiserX/Telegram-Archive/issues/423), with the debug trace and the row dump that made it a short hunt.
- **`VERIFY_MEDIA=true` no longer re-downloads an entire imported archive.** The importer stores a file's location relative to the media root. Verification read it as a plain path, which resolved against the working directory instead, so every imported file looked missing and was fetched again. On a 1 TB import that meant a 1 TB download and a doubled disk footprint. The same mismatch made the delete path skip the file while still removing its database row, orphaning bytes nothing ever reclaimed, and it could blank the recorded location of a file that was sitting on disk the whole time. All of these now resolve against the media root, and a path that would climb out of the archive resolves to nothing. ([#310](https://github.com/GeiserX/Telegram-Archive/issues/310))
- **A media URL no longer carries a chat id back to the browser.** A row the viewer could not build a key for kept its raw storage key, which contains the chat id, and the gallery sent it back as a pagination cursor. ([#423](https://github.com/GeiserX/Telegram-Archive/issues/423))
- **[`scripts/restore_chat.py`](https://github.com/GeiserX/Archive-TG/blob/v9.16.2/scripts/restore_chat.py) finds imported attachments.** It reported them as missing, because it joined their location to the backup root rather than the media root.

### Note

This release rewrites nothing. No database rows change, no files move, no media ids change. An archive already damaged by the re-download bug above keeps its duplicate rows and duplicate files. This stops more being made. The viewer half takes effect as soon as you pull the viewer image, with no backup run needed.

## [8.4.1] - 2026-08-26

### Fixed

- **The viewer no longer leaves a dead band below the message list on phones.** 8.4.0 sized the layout root to `100dvh`, meaning to keep bottom-anchored content clear of iOS Safari's retractable toolbar. Combined with the safe-area padding and `overflow: hidden` that `body` already carries, the dynamic unit resolved to less than the visible area, so the app rendered short and the space under the newest message went to waste. The layout root is back to what it was before 8.4.0. The scroll-to-latest button, whose clipping 8.4.0 also addressed, stays fixed — that was a separate cause and a separate fix.

## [8.4.0] - 2026-08-26

The viewer's colors are yours now, and two capture bugs are gone.

### Added

- **Seven color themes, picked from the sidebar header.** Slate (the palette the viewer has always had) stays the default; Telegram Night, AMOLED, Forest and Aubergine join it, plus two light modes — Day and Paper. The choice is remembered per browser, applied before the page paints, and shareable as a `?theme=` link. See [docs/VIEWER-THEMES.md](VIEWER-THEMES.md). ([#420](https://github.com/GeiserX/Telegram-Archive/pull/420))
- **`VIEWER_DEFAULT_THEME`** picks the palette a deployment hands to browsers that have not chosen one. A viewer's own choice always wins over it. ([#420](https://github.com/GeiserX/Telegram-Archive/pull/420))

### Fixed

- **The listener no longer misses the first message from a chat it has never backed up.** A new DM from someone you had never spoken to, or a group you had just joined, stayed invisible until the next scheduled sweep discovered it. The listener now reads the chat's type straight off the event — no extra network call — and applies exactly the decision the scheduled backup would. Chats your exclude lists or include-whitelists keep out of the archive are still never captured. Thanks to [@jordanfelle](https://github.com/jordanfelle). ([#416](https://github.com/GeiserX/Telegram-Archive/issues/415))
- **The scroll-to-latest button is whole again on phones.** It was rendering half off the bottom-left edge — a `relative` utility on the button was overriding its own positioning — and the app sized itself to `100vh`, which on phones includes the strip behind the retractable browser toolbar. ([#419](https://github.com/GeiserX/Telegram-Archive/pull/419))
- The example `docker-compose.yml` pinned 8.1.0, the last release that shipped amd64-only images, so anyone copying it onto an ARM machine got a version that could not run there. Thanks to [@skywinder](https://github.com/skywinder). ([#417](https://github.com/GeiserX/Telegram-Archive/pull/417))

### Internal

- A release can no longer ship stale pins or half its architectures. The image pins in `docker-compose.yml`, the README and the migration helper must name the version being released, and both publish workflows now read each pushed tag's manifest back from the registry and fail unless amd64 and arm64 are both in it. ([#418](https://github.com/GeiserX/Telegram-Archive/pull/418))

## [8.3.2] - 2026-08-25

Dependency maintenance. Nothing about how the archive behaves changes.

### Changed

- **Telethon 1.44.0** (scheme layer 227). Two of its fixes land on exactly this workload: it no longer times out handling server salts, and no longer burns CPU when Telegram closes a connection from its end. ([#412](https://github.com/GeiserX/Telegram-Archive/pull/412))
- FastAPI, Uvicorn, websockets, Alembic, BeautifulSoup, ijson and pywebpush each move up a minor or two; ruff, pytest and pre-commit follow on the development side. ([#412](https://github.com/GeiserX/Telegram-Archive/pull/412), [#410](https://github.com/GeiserX/Telegram-Archive/pull/410))
- Dependency updates now arrive with `uv.lock` already updated. They had been proposed against `pyproject.toml` alone, which CI refuses to resolve because it installs with `uv sync --locked` — so every one of them arrived with red checks that had nothing to do with the dependency. ([#411](https://github.com/GeiserX/Telegram-Archive/pull/411))

## [8.3.1] - 2026-08-24

### Fixed

- **The viewer rendered raw template over the whole UI.** 8.3.0's template lost the export modal's closing tags (a modal was spliced in mid-element); browsers recovered by force-closing open elements, which pushed every later modal outside Vue's mount target — they showed as un-compiled `{{ }}` overlays with dead buttons, covering the app on every browser. The structure is restored, and a new structural test makes the whole class unshippable: the template must parse perfectly balanced, with every modal inside the mount target. ([#408](https://github.com/GeiserX/Telegram-Archive/pull/408))

## [8.3.0] - 2026-08-23

Fidelity and scale: the archive now keeps what official clients show — formatting, forward origins, link previews, the media kinds that used to vanish — searches it through a real text index, and survives gigabyte imports. Every change shipped through its own reviewed PR.

### Added

- **Real full-text search.** Searching a chat (or everything) uses a proper text index — SQLite FTS5 with trigger-maintained sync, PostgreSQL stored `tsvector` with a GIN index — with official-app word-prefix semantics and diacritics folding (`cafe` finds `Café`). Databases without the index layer, and punctuation-only searches, keep the old substring behavior. Query tokenization was proven against each engine's real parser, hostile input included. ([#404](https://github.com/GeiserX/Telegram-Archive/pull/404))
- **Message formatting survives the archive.** Bold, italic, strikethrough, code, quotes, spoilers, custom links and the rest are captured as entities on both the sweep and the real-time listener — edits included — and the viewer renders them: spoilers blur until clicked, links are scheme-checked, malformed nesting is clipped safely. Formatting-only edits no longer masquerade as content edits. ([#402](https://github.com/GeiserX/Telegram-Archive/pull/402))
- **Forwards keep their origin.** Who a message was forwarded from is stored — channel-post pointer included — and the viewer header links to the origin when it is archived, resolving it across pages and for metadata-only forwards. ([#400](https://github.com/GeiserX/Telegram-Archive/pull/400))
- **Nine media kinds stop vanishing.** Venues, dice, invoices, stories, giveaways and their results, live locations, games and unsupported media render as labeled chips instead of empty bubbles; invoice amounts format by their currency's minor units. ([#401](https://github.com/GeiserX/Telegram-Archive/pull/401))
- **Link-preview images download like any photo.** A webpage embed's image — photo- or document-backed — is fetched and rendered on the preview card instead of being silently dropped. ([#403](https://github.com/GeiserX/Telegram-Archive/pull/403))
- **Gigabyte exports import, and interrupted imports resume.** `result.json` streams one message at a time (memory stays flat no matter the file size), progress checkpoints per chat, and re-running the same command on the same file skips finished chats and replays the interrupted one to a state identical to an uninterrupted run — no `--merge` needed. Truncated files fail loudly with progress preserved. ([#406](https://github.com/GeiserX/Telegram-Archive/pull/406))
- **Imported media is adopted, not re-downloaded.** When the API sweep reaches a message whose file arrived via a Telegram Desktop import, it re-keys the imported record and reuses the on-disk file — no duplicate row, no duplicate download. `backfill-topics <chat_id>` restores forum topics on imported chats (exports carry no topic metadata) by resetting the sweep cursor and re-sweeping text-only with the footguns disabled. ([#405](https://github.com/GeiserX/Telegram-Archive/pull/405))
- **Every message has a shareable link.** Copy a deep link to any archived message, and paste a `t.me` link into the search box to jump straight to the archived copy. ([#399](https://github.com/GeiserX/Telegram-Archive/pull/399))
- **An archive status panel that answers "is it healthy right now".** Sync recency, media backlog, listener liveness and storage at a glance. ([#398](https://github.com/GeiserX/Telegram-Archive/pull/398))
- **A what-changed feed.** The deletions and edits the archive preserved, browsable in one place. ([#397](https://github.com/GeiserX/Telegram-Archive/pull/397))

### Fixed

- The export command's advertised date-range flags actually filter the export stream. ([#396](https://github.com/GeiserX/Telegram-Archive/pull/396))
- Chat filter ids missing the `-100` prefix auto-correct instead of silently matching nothing, and a numeric env-var typo names the variable instead of reading like a Python bug. ([#395](https://github.com/GeiserX/Telegram-Archive/pull/395), [#390](https://github.com/GeiserX/Telegram-Archive/pull/390))
- Excluding the General topic actually excludes its messages — Telegram omits the topic marker for General, which used to bypass the filter. ([#394](https://github.com/GeiserX/Telegram-Archive/pull/394))
- A notification burst can no longer grow the viewer's task set without bound. ([#391](https://github.com/GeiserX/Telegram-Archive/pull/391))
- The importer no longer erases captured usernames and phone numbers: user updates write only the fields the import actually observed. ([#406](https://github.com/GeiserX/Telegram-Archive/pull/406))
- Two tests that could never fail now can — the version-dedup ON CONFLICT clause and the max-message-id checkpoint are both mutation-gated. ([#393](https://github.com/GeiserX/Telegram-Archive/pull/393), [#392](https://github.com/GeiserX/Telegram-Archive/pull/392))

Upgrading needs no manual steps: migration 028 (the search index) runs automatically and is safe to re-run; existing rows are indexed on first upgrade.

## [8.2.0] - 2026-08-22

The largest maintenance release to date: one headline feature (the outbound event webhook, [#336](https://github.com/GeiserX/Telegram-Archive/issues/336)) on top of a systematic sweep of the whole codebase — capture, database, viewer, importers, CI and operations. Every change below shipped through its own reviewed PR.

### Added

- **Outbound event webhook — get pinged the instant a message is edited or deleted.** Opt-in via `EVENT_WEBHOOK_ENABLED`: the real-time listener fires an HTTP request the moment it commits an edit or deletion, with a fully templated body (`{placeholder}` / `{placeholder|filter}` substitution, auto-escaped for the declared Content-Type), per-chat filtering, custom method and headers — point it at ntfy, Gotify, Slack, Discord or anything you run. Deleted text is included in **both** `DELETION_MODE=soft` and `hard`: the row is snapshotted inside the deleting transaction, before destruction. Delivery is fire-and-forget with bounded retry (3 attempts, 5s timeout, no redirects, 100 in-flight cap); the URL is treated as a capability secret and never logged. Sweep-detected changes deliberately do not fire it, and startup warns about flag combinations under which a selected event can never fire. ([#336](https://github.com/GeiserX/Telegram-Archive/issues/336), [#388](https://github.com/GeiserX/Telegram-Archive/pull/388))
- **Tap a #hashtag or $cashtag to see everything using it.** Hashtags and cashtags in archived messages are now links that run a scoped search. ([#321](https://github.com/GeiserX/Telegram-Archive/pull/321))
- **Link previews are archived with the message.** The preview Telegram rendered (title, description, site name, image) is captured alongside the text, so a link that later dies keeps its preview in the archive. ([#323](https://github.com/GeiserX/Telegram-Archive/pull/323))
- **A dead archiver no longer looks healthy.** The backup container exposes a real liveness signal tied to the scheduler actually ticking, instead of "the process exists". ([#327](https://github.com/GeiserX/Telegram-Archive/pull/327))
- **Gap-fill reports history missing before the earliest archived message.** Leading holes — history that predates the first archived message — are detected and reported (never auto-fetched), and probe errors are counted honestly. ([#363](https://github.com/GeiserX/Telegram-Archive/pull/363))

### Fixed

**Capture correctness**

- Quoted-reply excerpts are captured with the message instead of being dropped. ([#362](https://github.com/GeiserX/Telegram-Archive/pull/362))
- A peerless deletion event can never tombstone a channel message by id collision again. ([#326](https://github.com/GeiserX/Telegram-Archive/pull/326))
- Whitelist mode no longer wipes every other chat's `archived` flag with a fabricated `0`. ([#334](https://github.com/GeiserX/Telegram-Archive/pull/334))
- The deletion/edit sync pairs Telegram's response by message id, never by list position, so a partial response can no longer mis-attribute edits. ([#373](https://github.com/GeiserX/Telegram-Archive/pull/373))
- The incremental-backup cursor is monotonic — a stale sweep can no longer move it backwards and re-open a window that was already captured. ([#366](https://github.com/GeiserX/Telegram-Archive/pull/366))
- A message that vanishes mid-download finally counts against the media retry cap instead of retrying forever. ([#360](https://github.com/GeiserX/Telegram-Archive/pull/360))
- Gap-fill sees bot conversations. ([#351](https://github.com/GeiserX/Telegram-Archive/pull/351))
- `MAX_MEDIA_SIZE_MB` caps full-resolution photos too, and `0` (or negative) means "no limit" instead of "skip every file". ([#354](https://github.com/GeiserX/Telegram-Archive/pull/354), [#361](https://github.com/GeiserX/Telegram-Archive/pull/361))
- A failed chat-list refresh no longer silently stops all real-time capture. ([#339](https://github.com/GeiserX/Telegram-Archive/pull/339))
- Imports stop rewriting captured chats, speak the system's chat-type vocabulary, and a partial export can no longer amputate older history. ([#355](https://github.com/GeiserX/Telegram-Archive/pull/355), [#335](https://github.com/GeiserX/Telegram-Archive/pull/335))
- HTML imports no longer shift every message by the exporter's timezone, and offset-bearing datetimes everywhere are converted to UTC instead of relabelled. ([#364](https://github.com/GeiserX/Telegram-Archive/pull/364), [#365](https://github.com/GeiserX/Telegram-Archive/pull/365))

**Database & migrations**

- The SQLite→PostgreSQL migration can no longer silently lose rows mid-copy: the batched read is keyset-ordered, and the script says plainly that the backup container must be stopped during the copy. ([#368](https://github.com/GeiserX/Telegram-Archive/pull/368))
- A failed media-sharding relocate no longer leaves archived media unopenable — relocation is transactional with a content-hash adoption guard and an orphan sweep at migration start. ([#371](https://github.com/GeiserX/Telegram-Archive/pull/371))
- Deleting a chat purges its push subscriptions and serializes concurrent deletes (`FOR UPDATE`), and excluding a chat purges it no matter which folder it lives in. ([#357](https://github.com/GeiserX/Telegram-Archive/pull/357), [#356](https://github.com/GeiserX/Telegram-Archive/pull/356))
- Media verification never destroys a file before its replacement exists, and verification streams the table instead of materialising it. ([#325](https://github.com/GeiserX/Telegram-Archive/pull/325), [#332](https://github.com/GeiserX/Telegram-Archive/pull/332))
- The crash-loop guards in migrations 007–013 have regression tripwires, and `DB_TYPE` letter-case can no longer skip migrations. ([#347](https://github.com/GeiserX/Telegram-Archive/pull/347), [#346](https://github.com/GeiserX/Telegram-Archive/pull/346))

**Viewer & web**

- Clicking the playing audio track no longer shows someone else's conversation in a forum, and audio errors surface instead of failing silently. ([#367](https://github.com/GeiserX/Telegram-Archive/pull/367))
- A restricted viewer can no longer see archive-wide totals when the stats cache is thin — stats fail closed. ([#369](https://github.com/GeiserX/Telegram-Archive/pull/369))
- Share-token verification no longer freezes the viewer's event loop. ([#324](https://github.com/GeiserX/Telegram-Archive/pull/324))
- All frontend assets are vendored — no CDN can ship script into an archive session — and the shipped debug page is gone, along with exception text in route logs. ([#342](https://github.com/GeiserX/Telegram-Archive/pull/342), [#322](https://github.com/GeiserX/Telegram-Archive/pull/322))
- WebSocket connections and per-socket subscriptions are capped, and the realtime notifier rides the listener's own engine instead of a process-global. ([#341](https://github.com/GeiserX/Telegram-Archive/pull/341), [#358](https://github.com/GeiserX/Telegram-Archive/pull/358))
- A broken media volume reports what it is instead of "Database temporarily unavailable". ([#353](https://github.com/GeiserX/Telegram-Archive/pull/353))
- A GIF that finishes downloading mid-session starts playing without a reload. ([#359](https://github.com/GeiserX/Telegram-Archive/pull/359))

**Operations, Docker & CI**

- `docker stop` ends in a clean shutdown instead of SIGKILL, and container logs rotate instead of filling the disk. ([#328](https://github.com/GeiserX/Telegram-Archive/pull/328))
- A late backup tick runs instead of being silently dropped. ([#331](https://github.com/GeiserX/Telegram-Archive/pull/331))
- Every documented `.env` variable actually reaches the containers, and real-time pushes reach the viewer on the stock SQLite compose stack. ([#333](https://github.com/GeiserX/Telegram-Archive/pull/333), [#343](https://github.com/GeiserX/Telegram-Archive/pull/343))
- The backup image stops shipping a 182 MB C toolchain, and the viewer image ships only what the viewer can import. ([#352](https://github.com/GeiserX/Telegram-Archive/pull/352), [#338](https://github.com/GeiserX/Telegram-Archive/pull/338))
- CI publishes the multi-arch images it set up QEMU for, and a dispatch republish rebuilds the tagged commit instead of re-stamping a version onto main. ([#337](https://github.com/GeiserX/Telegram-Archive/pull/337), [#340](https://github.com/GeiserX/Telegram-Archive/pull/340))
- The viewer's shutdown no longer hangs into SIGKILL on a dead database socket. ([#372](https://github.com/GeiserX/Telegram-Archive/pull/372))

### Performance

- Opening a big forum's topic list stops aggregating every message row: the widened covering index takes the scoped aggregate from 19.0 ms to 1.3 ms at 60k rows. ([#370](https://github.com/GeiserX/Telegram-Archive/pull/370))
- A cold gallery grid decodes each missing thumbnail once, not once per concurrent request, and gallery pages stop sorting every media row in the chat. ([#348](https://github.com/GeiserX/Telegram-Archive/pull/348), [#349](https://github.com/GeiserX/Telegram-Archive/pull/349))
- Video thumbnails warm at capture time instead of first view. ([#350](https://github.com/GeiserX/Telegram-Archive/pull/350))
- Media hashing and thumbnailing leave the event loop; per-message reaction locks and sender re-upserts that were guaranteed no-ops are skipped. ([#329](https://github.com/GeiserX/Telegram-Archive/pull/329), [#330](https://github.com/GeiserX/Telegram-Archive/pull/330))
- A new realtime message stops re-walking every loaded message object in the viewer. ([#359](https://github.com/GeiserX/Telegram-Archive/pull/359))

### Test infrastructure

- The suite's dark branches got lit: shared-store dedup matching, the viewer lifespan restart path, and real EXPLAIN-plan assertions for the new indexes. ([#344](https://github.com/GeiserX/Telegram-Archive/pull/344), [#345](https://github.com/GeiserX/Telegram-Archive/pull/345), [#312](https://github.com/GeiserX/Telegram-Archive/pull/312))

### Fixed (review-cycle hardening, merged after the sweep)

- The realtime viewer listener re-raises cancellation instead of swallowing it, and its teardown is bounded — a dead database socket can no longer hang viewer shutdown into SIGKILL. ([#372](https://github.com/GeiserX/Telegram-Archive/pull/372))
- Chat-action handlers carry precise types, forward ids use marked form everywhere, and `VIEWER_TIMEZONE`/`STATS_CALCULATION_HOUR` validate at construction. ([#374](https://github.com/GeiserX/Telegram-Archive/pull/374), [#375](https://github.com/GeiserX/Telegram-Archive/pull/375), [#376](https://github.com/GeiserX/Telegram-Archive/pull/376))
- A premium-flood answer (`FloodPremiumWaitError`) pauses the reaction re-sweep and the connect retry exactly like a plain flood, in every catch site including the fallback fetch. ([#377](https://github.com/GeiserX/Telegram-Archive/pull/377))
- `DATABASE_TIMEOUT` finally reaches SQLite's `busy_timeout` — and `nan`/`inf`/sub-millisecond values can neither abort startup nor silently disable the wait. ([#378](https://github.com/GeiserX/Telegram-Archive/pull/378))
- Dead capture code removed, and the mass-operation story now matches what actually runs; non-positive limiter settings fail loudly instead of silently disarming the mass-deletion guard. ([#379](https://github.com/GeiserX/Telegram-Archive/pull/379), [#380](https://github.com/GeiserX/Telegram-Archive/pull/380))
- The stock two-container SQLite stack live-updates with zero config: the internal push secret is auto-shared through the volume both containers already mount, published atomically behind a private-file read contract. ([#381](https://github.com/GeiserX/Telegram-Archive/pull/381))
- Push notifications reuse the sender-name the listener already resolved, and forwarded-source names are resolved once per source per run with FIFO eviction at the cache cap. ([#382](https://github.com/GeiserX/Telegram-Archive/pull/382), [#383](https://github.com/GeiserX/Telegram-Archive/pull/383))
- The hygiene pre-commit hooks run in CI (tokenless, read-only job), so a fork PR can no longer bypass them. ([#384](https://github.com/GeiserX/Telegram-Archive/pull/384))
- A media row whose file vanished before download still gets its retry row, parallel downloads pay the flood-limited auth export once per DC instead of once per file (and a cancelled build closes every sender), and gallery pages count messages — not media rows — against the page LIMIT. ([#385](https://github.com/GeiserX/Telegram-Archive/pull/385), [#386](https://github.com/GeiserX/Telegram-Archive/pull/386), [#387](https://github.com/GeiserX/Telegram-Archive/pull/387))

## [8.1.0] - 2026-08-19

### Added

- **Capture filters resolve per account.** 8.0 made credentials per-account but left every capture filter global, so an account added to a whitelisted install captured only the intersection of that whitelist with its own dialogs — observed shrinking a real second account to a fraction of its chats, silently. Every filter can now be overridden per account the way sessions already resolve: `TG_ACCOUNT_<N>_CHAT_IDS`, `TG_ACCOUNT_<N>_CHAT_TYPES`, the include/exclude lists (global and per-type), `TG_ACCOUNT_<N>_PRIORITY_CHAT_IDS` and `TG_ACCOUNT_<N>_SKIP_MEDIA_CHAT_IDS` — the indexed variable wins for that account, the global one is the fallback, so an install without overrides behaves exactly as before. An empty indexed value inherits (Compose's `${VAR:-}` idiom injects empty strings, and silently clearing a whitelist would widen capture); the literal token `none` is the explicit-empty override, so `TG_ACCOUNT_2_CHAT_IDS=none` runs account 2 type-based while account 1 keeps its whitelist. Startup logs each account's effective scope as counts, so an inherited filter is visible on day one. ([#313](https://github.com/GeiserX/Telegram-Archive/issues/313), [#319](https://github.com/GeiserX/Telegram-Archive/pull/319))

### Fixed

- **Per-account state no longer collides between accounts.** Five metadata caches were keyed globally while chat ids stopped being globally unique in 8.0: followed-migration ids leaked from one account's sweep into the other's live-accept set, two whitelisted accounts overwrote each other's unresolved-id suppression, reaction-resweep cursors and per-chat failure records crossed accounts, and one account's listener stopping cleared the "listener active" flag while the other still listened. All five are account-scoped now — account 1 keeps the bare legacy keys, so existing installs read their history unchanged — and the viewer reports listener status across accounts (active when any listener is up, since the earliest). ([#319](https://github.com/GeiserX/Telegram-Archive/pull/319))

## [8.0.3] - 2026-08-19

### Fixed

- **Chats that two accounts share receive live updates again.** Since 8.0 a chat id can belong to two accounts, and the realtime path resolved each event by bare chat id: once a second account shared the chat, the lookup became ambiguous and the viewer dropped the frame. Dropping was the right refusal — a frame naming a chat a subscriber is not entitled to would leak it — but the consequence was that every shared chat went realtime-dead for everyone, steadily, until the next page load. Events now carry the account that captured them, the viewer resolves the (account, chat) pair — the primary key, which cannot be ambiguous — and the short-lived resolution cache keys on the same pair, so one account's ref is never served to the other account's subscribers. A payload without the account (an older backup container mid-upgrade) keeps the old drop-on-ambiguity guard, so a mixed-version deploy degrades to the previous behavior instead of ever leaking. ([#315](https://github.com/GeiserX/Telegram-Archive/issues/315), [#317](https://github.com/GeiserX/Telegram-Archive/pull/317))

### Changed

- **Dropped `idx_messages_chat_id`, an index no query plans against.** It shipped with the initial schema and is a strict prefix of two later composites — `(chat_id, id)` and `(chat_id, date DESC)` — either of which serves a bare chat-id predicate. Measured on two live archives, including a large production instance: zero steady-state scans; the only period it ever carried plans was while the composite indexes were accidentally absent, which is exactly the drift migration `024` now heals on its own. Migration `025` drops it where present, saving one index write per archived message plus its disk footprint, and `downgrade()` restores it. Contributed by [@jordanfelle](https://github.com/jordanfelle), with the `pg_stat_user_indexes` evidence to prove it. ([#316](https://github.com/GeiserX/Telegram-Archive/pull/316))

## [8.0.2] - 2026-08-18

### Fixed

- **The chat list could take minutes, or never finish, on an archive missing an index it was never told it lacked.** `get_all_chats` reads each chat's last message through a correlated `MAX(messages.date)` subquery — one seek per chat against `idx_messages_chat_date_desc`. Where that index is absent, every listed chat instead scans its own messages, so listing chats costs a read of the archive: on the installation that reported this, chat-list queries ran for twenty to thirty-five minutes and stacked up until the database served nothing else. The index has been declared in models.py since migration `002`, which is exactly why nobody noticed it could be missing. `Base.metadata.create_all(checkfirst=True)` — how the SQLite→PostgreSQL move builds its target schema — skips a table *and every index on it* once the table exists, `checkfirst` being per-table and not per-index; an index added to models.py after a database was created therefore never appears in it, while the migration that would have added it is skipped too because the database was stamped past that revision. Migration `024` recreates `idx_messages_chat_date_desc` and `idx_messages_chat_pinned` wherever they are absent, and is a no-op on the databases that have them. Restoring them took that query from over twenty minutes to 39 ms on the affected archive. ([#314](https://github.com/GeiserX/Telegram-Archive/pull/314))
- **A viewer restricted to a few chats made the server read every chat in the archive, four times per page load.** Entitlements were applied in Python after the fact: the chat list, the folder list, the archive counter and the statistics panel each loaded every chat row and then filtered, so the narrower a viewer's grant, the more work their page cost — a restricted account paid an 18× penalty over an unrestricted one on the same page. Visibility now compiles to SQL, from the same `ChatScope` definition the per-row check uses, so the two cannot drift apart: a viewer entitled to one chat touches one row instead of every chat in the archive. An empty grant emits an explicitly false predicate rather than relying on how a database renders `IN ()` — access control should not rest on that. Unrestricted access is unchanged, byte-for-byte the same statements as before, and 6,006 comparisons across 546 grant configurations confirmed the SQL filter admits and refuses exactly what the Python one did. ([#314](https://github.com/GeiserX/Telegram-Archive/pull/314))

## [8.0.1] - 2026-08-16

### Fixed

- **An archive holding messages whose chat no longer exists can now upgrade.** The first real production archive to attempt the 8.0 upgrade was refused by it: years of Telegram's group→supergroup renumbering had left messages and sync rows whose `chats` row was long gone, and recreating the composite foreign keys re-checks every row, so migration `022` aborted on the first orphan it met — on PostgreSQL these rows hide behind a `convalidated` flag that still reads true, because the bulk copies that let them in (the SQLite→PostgreSQL mover among them) run with enforcement disabled and nothing ever re-checks. The transaction rolled back cleanly, exactly as designed, but a refusal keeps that history hostage on 7.x forever — and an archive old enough to carry renumbering scars is precisely the archive 8.0 exists for. Migration `022` now creates a neutral placeholder chat for every distinct chat id that `messages`, `sync_status`, `forum_topics` or `chat_folder_members` still references and `chats` no longer holds — typed by the id pattern alone, empty title, never anything derived from message content — before it touches those tables. The placeholders ride the same machinery as every real chat (account 1, minted ref, recreated keys), so the formerly orphaned history becomes first-class and the viewer serves it under its placeholder chat: after this upgrade you may find chats with no title in your sidebar, and they are exactly that recovered history. SQLite archives carried the same orphans *through* `022` silently instead of failing on them; the same step now heals them too, so both backends land on the same end state. The one case this cannot reach is a SQLite archive that already completed the 8.0.0 upgrade with orphans aboard — `022` never runs twice, so that history stays as unreachable as it was on 7.x. ([#308](https://github.com/GeiserX/Telegram-Archive/pull/308))

## [8.0.0] - 2026-08-16

### Breaking

- **One archive can now hold more than one Telegram account, and the database is rewritten once to make that safe.** Every chat, message, media row, sync cursor, forum topic and folder is now keyed by the account that captured it. Migration `022` performs the rewrite in a single transaction on both SQLite and PostgreSQL; your existing history becomes account 1, and nothing on disk moves — media stays exactly where it is. The keys had to change rather than gain a decorative column, because a chat id, a message id, a topic id and a folder id are each only unique *within* one account: a second account's edit history hashed identically to the first's and was silently discarded, its folders (which every account numbers from 2) took over the first account's membership rows, and its copy of a shared message read the first account's "outgoing" flag. Read **[docs/UPGRADING-8.0.md](UPGRADING-8.0.md)** before you upgrade, and take a backup — that guide exists because this is the one release where the way back is a restore. ([#302](https://github.com/GeiserX/Telegram-Archive/pull/302))
- **Downgrading past migration `022` is refused, deliberately.** Once a second account exists the old keys cannot identify a row: two messages that differ only by account collapse onto one key, so a reversal would have to choose whose copy of every shared message, folder and edit history to destroy. An *interrupted* upgrade needs no rollback at all — the migration is one transaction, so a failure leaves a byte-for-byte intact 7.x database that the previous image still runs. After a *successful* upgrade the way back is the backup taken before it, which is the only honest answer and the reason the guide asks for one first. ([#302](https://github.com/GeiserX/Telegram-Archive/pull/302))
- **Every viewer URL changes shape, so existing bookmarks and share links stop working.** Chat-scoped routes, the WebSocket protocol, media, thumbnails and avatars now address a chat by an opaque 22-character ref minted per chat, instead of by its Telegram chat id — so no chat id reaches a URL, the browser history or a reverse proxy's access log. One dependency resolves the ref and enforces access in a single query, replacing ten per-route permission preambles: an unknown ref, a malformed one and a chat you are not allowed to see all answer an identical 404, so nothing distinguishes them. Open the chat from the sidebar and bookmark it again; share links must be minted again. The archive itself is untouched. ([#304](https://github.com/GeiserX/Telegram-Archive/pull/304))
- **Admin writes now carry `allowed_accounts` and `allowed_chat_refs` in place of `allowed_chat_ids`.** A write still sending the old field is rejected with a 400 that names the replacement, rather than being reinterpreted — an unconverted `[123, 456]` read under the new meaning would be "account 123, chat 456" and would *grant* access rather than deny it. The rules are: `null` means unrestricted, a list means exactly those and nothing else, and anything unparseable means nothing at all. Migration `022` converts every restricted viewer, session and share token as part of the rewrite, so existing grants keep working without being re-entered. The 7.x `allowed_chat_ids` column is never read as a grant again; 8.0 keeps writing a deny-only marker into it purely so a rollback to a 7.x image cannot widen anyone's access. ([#302](https://github.com/GeiserX/Telegram-Archive/pull/302), [#304](https://github.com/GeiserX/Telegram-Archive/pull/304))
- **`POST /api/push/subscribe` takes `chat_ref` where it took `chat_id`.** The browser resubscribes on its own the next time you open the viewer; a subscription made by your own script needs the field renamed. ([#304](https://github.com/GeiserX/Telegram-Archive/pull/304))

### Added

- **One archive, many Telegram accounts.** Accounts are declared as indexed environment variables (`TG_ACCOUNT_1_*`, `TG_ACCOUNT_2_*`, …), each with its own session file, and the scheduled sweep runs them one after another rather than at once — two accounts on one connection is how you get rate-limited on both. Each account keeps its own chats, its own sync cursors and its own folder numbering, and the viewer serves every account a login is entitled to see. Upgrading needs no configuration at all: if no indexed account is declared, account 1 is synthesized from the `TELEGRAM_API_ID` / `TELEGRAM_API_HASH` / `TELEGRAM_PHONE` you already have, and it adopts the session you already logged in with — so a single-account install keeps running exactly as before, without a re-login. Account rows are owned by the Telegram user id, not the variable position, so re-ordering the variables can never split or steal an account's data. ([#302](https://github.com/GeiserX/Telegram-Archive/pull/302), [#305](https://github.com/GeiserX/Telegram-Archive/pull/305))
- **Search is dramatically faster on PostgreSQL.** A trigram GIN index (`pg_trgm`) backs message search, so a substring query stops scanning the whole table. PostgreSQL only — SQLite search is unchanged — and migration `023` creates both the extension and the index. Contributed by [@jordanfelle](https://github.com/jordanfelle). ([#301](https://github.com/GeiserX/Telegram-Archive/pull/301))

### Fixed

- **An initial backup of an account with many chats can now finish.** `get_dialogs()` pages internally in chunks of about a hundred, and with the app-wide flood threshold at zero a rate limit on any single page aborted the entire call — after which the retry restarted pagination from page one, re-walked every page that had already succeeded, and tripped the same later page again, every run forever. Floods are now absorbed in place up to `DIALOG_FLOOD_SLEEP_THRESHOLD` seconds (default 60) and the same page resumes, which is what already fixed the equivalent failure for media downloads. Verified against a production account of ~1,900 dialogs whose backup had never once completed. Contributed by [@jordanfelle](https://github.com/jordanfelle). ([#295](https://github.com/GeiserX/Telegram-Archive/issues/295), [#296](https://github.com/GeiserX/Telegram-Archive/pull/296))
- **One unreadable attachment no longer freezes a chat's backup forever.** Telegram returns an empty document for a file it can no longer retrieve; that object is truthy but carries no attributes, so walking it raised an error which aborted the whole dialog in the scheduled sweep and dropped the message outright — text included — in the real-time listener. Because the cursor is checkpointed before the offending message, every later run resumed at the same message and failed identically, while the run still reported "Backup completed successfully". An unusable document reference is now treated exactly like a missing one, in all five places that walked it. ([#283](https://github.com/GeiserX/Telegram-Archive/pull/283))
- **A single message that cannot be processed no longer stalls its chat, and is never skipped in silence.** Per-message failures are contained and counted instead of aborting the dialog, and the cursor is held at the first failed id so it can never checkpoint past unprocessed history. A message that has failed on two separate runs is then passed over, and the ids passed over are recorded durably, in the existing metadata table — so the freeze has an exit and the skip leaves a trace. The first failure still behaves exactly as before, so a transient error keeps its retry. Measured before the fix, one chat's runs kept growing — 10, 8, 10, 12, 14, 16 messages re-fetched — while the cursor never moved. ([#286](https://github.com/GeiserX/Telegram-Archive/pull/286), [#292](https://github.com/GeiserX/Telegram-Archive/pull/292))
- **The record of a passed-over message is now written before the cursor is allowed to move past it.** The write could fail — it had no retry for a locked database while the listener writes the same file — and the failure was swallowed while the cursor advanced anyway, recreating the exact silent skip the record exists to prevent, under a warning claiming the ids had been kept. Metadata reads and writes now retry lock contention like the sync cursor does, the give-up branch advances only once the record has actually landed, and the frozen half of the record is cleared when its message finally succeeds. ([#297](https://github.com/GeiserX/Telegram-Archive/pull/297))
- **A link in a message now goes to the host it displays.** Message text was escaped and then decoded again while building the link, and the browser decoded it a second time, so a character reference in the original text became a real character in the target: a message reading `https://good.example&#x40;evil.example/` rendered as a link to "good.example" while resolving to `evil.example`, because `&#x40;` became `@` and demoted the visible host to a username. Anyone who could message the archived account could plant one. The escape-then-decode round trip is gone rather than patched — the raw text is split on the URL pattern and each piece escaped exactly once — so there is no decode step left to exploit. Verified in a real browser across 36 payloads. ([#291](https://github.com/GeiserX/Telegram-Archive/pull/291))
- **The viewer's access control can no longer be bypassed, on either transport.** The WebSocket route resolved who you were differently from the HTTP routes, so with proxy auth and password auth both enabled a socket with no credentials was accepted with no chat restrictions at all, while a genuine restricted viewer got none of its own. Both now resolve through one shared resolver. The thumbnail route authorized the raw request string but resolved a different path from it, so a percent-encoded `..` read media from chats the viewer may not see; both media routes now check and normalize once, up front, so the string that is authorized is the string that selects the file. ([#290](https://github.com/GeiserX/Telegram-Archive/pull/290))
- **An archived HTML or SVG attachment can no longer run as a script against your viewer session.** Only images, video, audio and PDFs are still served inline; everything else downloads. Access-controlled media and thumbnails are no longer marked cacheable by shared proxies, and viewers who may not download are no longer handed thumbnail URLs that refuse them. ([#290](https://github.com/GeiserX/Telegram-Archive/pull/290))
- **A crafted image can no longer exhaust the viewer's or the archiver's memory.** Thumbnail generation is gated on decoded pixel count rather than file size, so a file that is small on disk and enormous once decoded — which any Telegram contact can send — is refused. The gate is format-aware, so large JPEGs still produce thumbnails, and it now covers the video lane, where a crafted file renamed with a video extension previously skipped the check entirely. The same gate was added to the pre-generated thumbnails in the backup process. Thumbnails are written to a temp file and atomically replaced, so a concurrent reader can never cache a torn image, and a failed video thumbnail is remembered instead of being retried on every request. ([#286](https://github.com/GeiserX/Telegram-Archive/pull/286), [#287](https://github.com/GeiserX/Telegram-Archive/pull/287))
- **One unreachable push endpoint no longer stalls the viewer for everyone.** The web-push fan-out runs off the event loop, concurrently, with a real timeout. Password, token and share-token hashing moved off the event loop too, and avatar lookup no longer scans a directory there, so one request can no longer freeze every other request and WebSocket frame. A broadcast now iterates a snapshot, so a client connecting or disconnecting mid-send no longer aborts delivery to everyone else. ([#287](https://github.com/GeiserX/Telegram-Archive/pull/287), [#290](https://github.com/GeiserX/Telegram-Archive/pull/290))
- **Re-importing a Telegram Desktop export over an already-archived chat no longer erases what was captured.** The upsert set every column, so an `import --merge` NULLed the ones the importer did not supply: reply and topic pointers, album grouping, migration markers and forward provenance. The importer also no longer asserts values it cannot know, so a re-import preserves the captured ones while a fresh import still gets correct defaults. ([#288](https://github.com/GeiserX/Telegram-Archive/pull/288))
- **Opening the chat list, the media gallery or a forum topic list stops scanning whole histories.** `/api/chats` no longer aggregates the entire messages table on every request. Chat and message pagination now order by a total key, so rows can no longer repeat or vanish between pages, and the second, unused media read per message page is gone. ([#288](https://github.com/GeiserX/Telegram-Archive/pull/288))
- **A failed login is always recorded.** Values are clamped to their column widths and NUL bytes replaced, so a crafted username can no longer make the audit insert fail silently on PostgreSQL. ([#288](https://github.com/GeiserX/Telegram-Archive/pull/288))
- **Typing in a search box no longer fires a full-chat scan on every keystroke.** The chat-header and message search boxes debounce and cancel superseded requests. Media-gallery, topic-list, statistics and pinned-message loads are all guarded against stale responses, so a slow answer that outlives the chat you were in no longer paints the previous chat's data — counts, pinned banner and all — into the new one. ([#289](https://github.com/GeiserX/Telegram-Archive/pull/289), [#298](https://github.com/GeiserX/Telegram-Archive/pull/298))
- **Clicking a notification always does something.** The service worker focuses an open tab when it can and otherwise opens the deep link, instead of relying on a message channel that may not be listening yet. ([#289](https://github.com/GeiserX/Telegram-Archive/pull/289))
- **The viewer no longer creates database tables underneath a running migration.** The viewer image ships no migrations and cannot run them, yet it built the schema on every SQLite start — and since compose starts both containers together, it could add tables while the backup container was migrating or inspecting the file, crash-looping what is usually the only copy of someone's Telegram history. The viewer now builds a schema only into a database with no tables at all. Fresh installs are unaffected. ([#294](https://github.com/GeiserX/Telegram-Archive/pull/294))
- **The two schema paths are now provably identical, and both databases are tested for real.** SQLite was built by the models and PostgreSQL only by migrations, so the two drifted with nothing able to notice: 54 differences on SQLite and 50 on PostgreSQL when first measured. One was a live bug — `media.file_path` was 500 characters on a real PostgreSQL install but unbounded in the models, so a long media path hard-failed there and worked on SQLite. Migration `021` aligns them: nullability on 35 columns, the declared defaults, that widening, a missing foreign key on reactions, eight SQLite integer widths, and an empty table left behind by an older migration. Every step reads the live schema first and does nothing where the shape already matches. ([#293](https://github.com/GeiserX/Telegram-Archive/pull/293))
- **Revoking access now closes the channels that were already open.** Logging out, deactivating or deleting a viewer, revoking a share token and session expiry used to stop future logins while the principal's open WebSocket kept receiving events and its push subscriptions kept firing notifications that carry sender names and message text — nothing ever deleted the subscription rows, and delivery trusted the grant snapshot taken at subscribe time. Every revoking path now closes the matching sockets, purges the principal's push subscriptions, and push delivery double-checks that a subscription's owner still exists before sending; logging out also unsubscribes the browser itself. A fully idle expired socket can persist up to one cleanup sweep — the deliberate price of keeping session checks off the message-delivery path. ([#306](https://github.com/GeiserX/Telegram-Archive/pull/306))
- **Migration `021` hardened before it ever shipped.** Databases provisioned by the models never gained the audit-log indexes, so the admin audit page scanned in full forever; the revoked-token backfill resurrected share tokens 7.x treated as dead, and now fails closed instead; and a crash immediately after a rebuild step left a temporary table behind that crash-looped every restart, which is now cleared defensively before each rebuild. ([#300](https://github.com/GeiserX/Telegram-Archive/pull/300))
- **A percent-encoded database URL, or a raw `%` in a PostgreSQL password, no longer crash-loops the backup container.** Dead configuration calls that choked on it are gone, and credentials are decoded before use. A separate crash loop is fixed alongside it: the container's SQLite path chain omitted `DATABASE_DIR`, so such an install was inspected at one path and migrated at another, and the initial migration then ran again against the real database. ([#285](https://github.com/GeiserX/Telegram-Archive/pull/285), [#293](https://github.com/GeiserX/Telegram-Archive/pull/293))
- **An archived attachment can no longer end up permanently unopenable.** Concurrent media ingest briefly published an intermediate name into the shared store, so a chat's symlink could be left pointing at a name that no longer existed; publishing is now atomic. The shared-media sharding migration moved relative symlinks a directory deeper without rewriting their targets, breaking every one it touched — targets are now rewritten as part of the move, and the migration is safe to re-run. A single unreadable file no longer aborts that migration, and with it the container's startup. ([#286](https://github.com/GeiserX/Telegram-Archive/pull/286))
- **A dead session fails immediately instead of burning the whole retry ladder**, a failed or cancelled live download no longer leaves an orphaned `.part` file behind, and the listener detaches its handlers when it stops, so a restart leaves one listener attached to the shared client rather than one more each time. ([#286](https://github.com/GeiserX/Telegram-Archive/pull/286))
- **More identifiers kept out of the logs.** An unhandled viewer error no longer writes the request path — which carries the chat id and the sender's filename — into the log, and the redaction sits inside the framework's own error handling, so the exception never reaches its unconditional traceback either. On the capture side, Telegram errors whose text spells out a chat or user id now log the error type only, closing at the sites that were missed the same leak class 7.33.2–7.33.4 addressed. Chat ids, media paths and message payloads are no longer written to the browser console. ([#286](https://github.com/GeiserX/Telegram-Archive/pull/286), [#289](https://github.com/GeiserX/Telegram-Archive/pull/289), [#290](https://github.com/GeiserX/Telegram-Archive/pull/290), [#297](https://github.com/GeiserX/Telegram-Archive/pull/297))

### Changed

- **The gates that publish images now test what they ship.** Both the merge gate and the publish gates run against a real PostgreSQL server, and the job fails if the PostgreSQL half of the suite skips — a silently skipped backend is how the schema drift above survived. Dependencies install from the lockfile, so the tests exercise the exact set the images ship rather than a fresh resolution. Third-party actions that can see the Docker Hub token are pinned to full commit hashes, code scanning now covers the viewer's JavaScript as well as the Python, and the publish path filters include the scripts and migrations that are baked into the image. ([#285](https://github.com/GeiserX/Telegram-Archive/pull/285), [#293](https://github.com/GeiserX/Telegram-Archive/pull/293), [#299](https://github.com/GeiserX/Telegram-Archive/pull/299))
- **Third-party assets in the viewer are pinned by content hash**, closing the CDN-compromise route into an authenticated viewer origin. ([#289](https://github.com/GeiserX/Telegram-Archive/pull/289))
- Documentation caught up with the code: the shipped compose file pinned an image 26 minor releases behind, the environment-variable table omitted variables that exist, and the example database URL pointed outside the mounted volume — where following it lost the archive when the container was recreated. ([#284](https://github.com/GeiserX/Telegram-Archive/pull/284))

## [7.33.6] - 2026-08-14

### Changed
- The README banner is now a single image built around the project logo, replacing the previous banner-plus-standalone-logo pair. Documentation only — nothing in the backup or viewer changed. ([#282](https://github.com/GeiserX/Telegram-Archive/pull/282))

## [7.33.5] - 2026-08-14

### Fixed
- **Media whose Telegram filename contains characters Windows rejects now downloads instead of failing five times and giving up.** A file name carrying a newline, a carriage return or any of the characters Windows reserves (`<`, `>`, `:`, `"`, `|`, `?`, `*`) could not be created there, so every attempt raised the same error and the item was retried to exhaustion on every run. Such names are now cleaned on every platform — not only on Windows — so a name computed on one machine matches the one computed on another and archives stay portable; trailing dots and spaces are stripped and reserved device names (`CON`, `NUL`, `COM1` and friends, including their superscript variants) are prefixed. Existing archives are unaffected: files already stored keep serving under their stored path. ([#280](https://github.com/GeiserX/Telegram-Archive/issues/280))

### Changed
- Dependency updates: `aiohttp` and `cryptography`.

## [7.33.4] - 2026-08-02

### Fixed
- **Error text no longer puts identifiers back into log lines that had just stopped naming them.** A filesystem error stringifies with the file it failed on, and a media path contains the chat-id folder, so any handler that logged the raw error reintroduced the identifier the previous two releases removed — including one line that shipped in 7.33.3 believing it was fixed. Filenames are now reduced to their basename where the parent folder is the identifier, so you can still see which file failed; avatar filenames are dropped outright, because there the identifier *is* the name. Error messages are kept wherever they cannot contain a path — a flood wait, an RPC reason — since that is where their diagnostic value is. Applied across the download, cleanup, thumbnail, deduplication and migration paths, plus the timeout and subprocess errors that print an entire command line. ([#277](https://github.com/GeiserX/Telegram-Archive/pull/277))

### Changed
- The check for this now fails on the whole class of mistake — any handler around a filesystem call that interpolates a raw error — rather than on the specific lines known to have leaked. It found seven further sites when it was introduced.

## [7.33.3] - 2026-08-02

### Fixed
- **Chat ids and chat titles are no longer written to the logs.** Deletion and import lines drop the id, the startup lines report how many chats are configured rather than which ones, and the viewer reports "N configured chat(s) not found" instead of naming each. The manually-run restore script deliberately keeps its ids: they are the operator's own arguments and the line is a confirmation before a destructive send. ([#274](https://github.com/GeiserX/Telegram-Archive/issues/274))

### Notes
- This stops new leakage only. Logs already written still contain chat ids and titles — rotate or delete them if that matters for your deployment.

## [7.33.2] - 2026-08-01

### Fixed
- **Your own account's first name, last name, username, phone number and Telegram id are no longer written to the logs.** Eleven places did so, all of them older than the rule that forbids it. The reason those lines existed — telling the operator that authentication succeeded and which account answered — is kept and improved: setup now compares the authenticated account against the configured phone number and reports whether they agree, instead of printing who it is. This covers the interactive setup flow too, since it logs through the same handler as the daemons and that stream may well be shipped off the machine.
- **Setup now fails when the stored session belongs to a different account.** It previously reported success in silence — a stale session from another account looked exactly like a clean login, and nothing further down the line checks identity, only authorization. A number written with `00` or with `+` is treated as the same number.
- A login credential that was printed to stdout, despite already being written to a private file, is no longer printed. ([#272](https://github.com/GeiserX/Telegram-Archive/issues/272))

### Changed
- A check now scans the whole source and script trees for any logging call reading an identifying attribute, rather than pinning the known lines, so this cannot quietly return.

## [7.33.1] - 2026-08-01

### Fixed
- **The filename in a voice or audio message is visible again.** The per-message download button added in 7.32.0 was being stretched to the full width of the bubble by a rule meant for inline media, which left its sibling text column at zero width — so the filename did not merely shift, it disappeared. The button is now 36×36 at every screen width, and the two links that are meant to span the bubble still do. ([#270](https://github.com/GeiserX/Telegram-Archive/issues/270))

## [7.33.0] - 2026-07-31

### Fixed
- **Audio auto-advance now plays through a chat of any size.** It previously stopped after roughly forty tracks in a large chat: the queue was collected by paging backwards from the newest item with a page cap, and in a big chat that walk never reached the track you were playing. The queue is now anchored on the playing track and extended in whichever direction playback is moving, so no page cap is needed. Views that are not a straight slice of the timeline — pinned-only, in-chat search, a topic pane, a jump window — seed the queue from the playing track rather than from a neighbouring row that is not really its neighbour. ([#266](https://github.com/GeiserX/Telegram-Archive/issues/266))
- **Audio bubbles are no longer stiltingly tall.** The duration and the playback status wrapped one character per line, because the bubble's text-wrapping rule let them collapse to a single glyph wide. ([#267](https://github.com/GeiserX/Telegram-Archive/issues/267))
- **A reply quote now shows who is being replied to** and what kind of media it was, rather than falling back to the word "Message" — which was every reply to a photo, voice note or file. Resolved for a whole page in one query, and degrading cleanly when the replied-to message is not in the archive. The pinned list shows the same. ([#268](https://github.com/GeiserX/Telegram-Archive/issues/268))
- **Media downloads recover from a long connection outage instead of failing until the next scheduled run.** After about a minute of failures Telethon marks itself disconnected and refuses every later request; only the scheduled job reconnected, so the listener could restart into the same error indefinitely. Connections now heal before the retry budget is spent, across every kind of call, and a chat is no longer abandoned on the first connection error while its messages are being read. ([#265](https://github.com/GeiserX/Telegram-Archive/issues/265))
- Connection logs no longer carry the account holder's name or phone number.

## [7.32.0] - 2026-07-31

### Added
- **Every media message has its own download button**, and downloads arrive under the file's original name rather than the internal storage name. This also repairs the download button in the media gallery. ([#261](https://github.com/GeiserX/Telegram-Archive/issues/261))

### Fixed
- **The audio queue can no longer skip across a hole in the timeline.** A page of tracks that could not be tied back to the one playing is now left unused instead of being merged, and media pages order correctly when several items share the same timestamp (they previously sorted as text: 9, 99, 8, 89, 80, 7). Jumping from the playbar to a track outside the loaded window now loads the messages around it. ([#257](https://github.com/GeiserX/Telegram-Archive/issues/257))
- **Media whose filename contains `#` or `?` loads instead of returning "not found."** URLs are now percent-encoded per path segment on both the client and the server. ([#258](https://github.com/GeiserX/Telegram-Archive/issues/258))
- **Service messages captured before 7.28.0 show their text again.** They were stored with empty text and are now rendered at display time from what was captured. "added" and "removed" messages deliberately say "Someone" rather than naming anyone: the affected person was never stored, and the sender is the admin who acted, so naming them would state the wrong person. ([#259](https://github.com/GeiserX/Telegram-Archive/issues/259))
- **The person named in a service message opens the sender popup**, for the actions where that person is the subject of the sentence. ([#260](https://github.com/GeiserX/Telegram-Archive/issues/260))
- **The playbar shows the message's date converted to your configured viewer timezone**, so it can no longer report the wrong calendar day near midnight. ([#262](https://github.com/GeiserX/Telegram-Archive/issues/262))
- **Voice notes captured by the real-time listener now carry their duration**, along with file size, type and dimensions, exactly like ones picked up by a scheduled backup — they previously rendered without a duration. Rows captured before this keep their empty duration until they are captured again. ([#263](https://github.com/GeiserX/Telegram-Archive/issues/263))
- **A media file that goes missing is retried again.** A failed re-download used to leave the row marked as downloaded with a path pointing at nothing, so the every-run retry never saw it and the file was gone for good.

## [7.31.2] - 2026-07-30

### Fixed
- **A failed request while loading more audio is no longer treated as "you have reached the oldest clip."** Pressing "previous" at the head of the queue silently restarted the current track when the request failed — a rate limit, an expired session, a server error — with nothing shown. The failure is now surfaced, the button keeps working so a later press can succeed, and only genuinely running out of older clips restarts the track. ([#254](https://github.com/GeiserX/Telegram-Archive/issues/254))

## [7.31.1] - 2026-07-29

### Added
- **Audio auto-advance continues past the messages currently loaded on screen.** The player pages the chat's voice and music history on its own — separately from the message list, so the two cannot interfere — and "previous" at the top of the queue fetches an older page on demand. Voice notes and music stay in separate queues. ([#254](https://github.com/GeiserX/Telegram-Archive/issues/254))

### Fixed
- Closing the player while it was fetching more of the queue no longer disables "previous" for the rest of the session.

## [7.31.0] - 2026-07-29

### Added
- **One global voice and audio player, replacing the separate player in every message bubble.** Starting a clip now stops the one before it, playback keeps going when you scroll away, and a persistent playbar gives you play/pause, previous/next, seeking, elapsed and total time, playback speed, the sender, chat and timestamp, and a close button. Clicking the playbar's details takes you to the source message. ([#250](https://github.com/GeiserX/Telegram-Archive/issues/250))
- **Playback continues automatically to the next clip.** Voice notes and music are separate queues, matching the official clients, so a run of voice messages never spills into a music file.
- **Playback speed (0.5×, 1×, 1.5×, 2×) is remembered per media type across sessions** and survives a change of track.
- Operating-system and lock-screen media keys work where the browser supports them.

### Notes
- Auto-advance is off for viewer accounts that are not permitted to download media, and stops after repeated load failures.
- Auto-advance does not load more messages into the list — that is left to the existing scroll behaviour — and the queue does not span chats.

## [7.30.0] - 2026-07-29

### Added
- **Sender details show the sender's photo at a readable size**, with the usual initials-on-gradient fallback when there is no photo.
- **The chat header avatar opens sender details in one-to-one chats.** Deliberately limited to private chats: in a group the header photo belongs to the group, not to a person. ([#240](https://github.com/GeiserX/Telegram-Archive/issues/240))

## [7.29.2] - 2026-07-29

### Fixed
- **The floating date while you scroll a chat shows the day you are actually looking at.** Every day's separator pinned itself to the top of the message list at the same time, so several dates stacked in one place and whichever painted last won — routinely a day unrelated to what was on screen. There is now a single date indicator above the message list that follows the topmost visible message, stays correct after an older page loads, reads the oldest loaded day when you are at the very beginning of a chat's history, and still opens the date picker when clicked. ([#249](https://github.com/GeiserX/Telegram-Archive/issues/249))

## [7.29.1] - 2026-07-28

### Fixed
- **Invalid or permanently unavailable peer identifiers no longer consume transient retry delays.** Terminal Telegram peer errors now fail immediately, allowing whitelist-based backup sweeps to skip stale entries and continue without repeated exponential waits.

## [7.29.0] - 2026-07-28

### Added
- **Historical jump windows now paginate in both directions.** Scrolling toward newer messages repeatedly loads forward pages and automatically returns to live updates when the current tail is reached. Topic scope, stale requests, and transient failures remain isolated.
- **Jump to Date now marks days containing archived messages.** Month availability is timezone- and topic-aware, uses the existing message-date index on SQLite and PostgreSQL, and leaves empty days selectable.

### Fixed
- **The Jump to Date month selector is readable in dark mode** on native browser dropdowns, including Windows Chromium.
- **Calendar navigation is accessible and race-safe.** The dialog supports keyboard focus and Escape, announces loading/errors/nearest-date jumps, works on short mobile viewports, and ignores cancelled or superseded date requests.

### Notes
- No database migration or configuration change is required.

## [7.28.0] - 2026-07-27

### Added
- **Historical sender names are preserved per message.** New imports and captures store the sender label seen with the message instead of resolving every old message through a mutable user profile. Existing rows keep their current behavior, and a stored snapshot is filled once but never rewritten by later sweeps.
- **Sender details are available from group avatars.** The dialog shows the archived name, a different latest-known profile name when available, and the numeric Telegram ID.

### Fixed
- **Telegram Desktop media imports are confined to the selected export and configured media directories.** Absolute paths, parent traversal, and escaping symlinks are rejected before files are read or written.
- **Imports now honor `MEDIA_MAX_FILENAME_BYTES`** for long and multibyte media names, and one failed media copy is skipped without aborting the remaining message history.
- **Imported supergroups show sender names and avatars** like live-captured groups.
- **Message runs have compact spacing within one sender's sequence and a larger gap when the sender changes.**

### Upgrade note
- Migration `020` adds the nullable `messages.sender_name` snapshot column automatically. Existing messages are not backfilled.

## [7.23.0] - 2026-07-18

### Added
- **Real-time reaction capture (`LISTEN_REACTIONS`, opt-in, default off).** With the listener enabled, reactions are now reconciled the moment they change instead of waiting for the next scheduled backup (previously up to the whole `SCHEDULE` interval behind). Reactions are stored as per-emoji aggregate counts; a removed reaction is retained (tombstoned) rather than silently dropped. Capture is best-effort by design — Telegram gives a user client no delivery guarantee for reaction updates, so the scheduled backup remains the reconciliation backstop. ([#219](https://github.com/GeiserX/Telegram-Archive/issues/219))
- `REACTION_DEBOUNCE_SECONDS` (default **1.5**) — coalesces a burst of reaction updates on the same message into a single write and broadcast, so a popular message can't thrash the database.

### Fixed
- **Reactions no longer lag the scheduled backup, and an add-then-remove between sweeps is preserved** instead of vanishing without a trace. ([#219](https://github.com/GeiserX/Telegram-Archive/issues/219))
- **A message whose edit timestamp changed only because of a reaction no longer shows a phantom "edited" marker.** Telegram bumps a message's edit date server-side when reactions change; the archive now advances its stored edit date only on a real text change (fixed for both the real-time listener and the scheduled/backfill paths), so "edited" reflects genuine edits and real edits are never hidden.
- **Reaction removals down to zero are now persisted**, and a reaction's first-seen timestamp is preserved across re-scans (the scheduled backup previously reset it every run and never cleared reactions back to empty).

### Changed
- Reaction storage moved to per-emoji aggregate counts with a retain-on-removal tombstone; per-user reaction attribution is intentionally not persisted (a user client only sees a small, unreliable preview of who reacted, so it cannot be tracked accurately). Broadcast-channel reactions are aggregate-only by Telegram policy.

### Upgrade note
- Migration `018` (adds `reactions.removed_at` and a `(chat_id, message_id)` index) runs automatically on first start; it is idempotent and requires no action.

## [7.22.0] - 2026-07-15

### Fixed
- **Jumping to a message (from the media gallery, a reply, or the calendar) now actually lands on the target instead of the latest messages.** The window request was silently ignored by the backend and returned the newest page; the target row also had no scroll anchor, so even a correct window wasn't scrolled to. The window is now fetched correctly (with context on both sides of the target), the target is anchored and highlighted, the realtime poll and the WebSocket live-update path are both paused while viewing a detached window, and calendar date-jumps use the same path (removing an older gap-fill loop that failed for dates far back). ([#213](https://github.com/GeiserX/Telegram-Archive/issues/213))
- **Anonymous access is now read-only.** When the viewer is exposed without authentication, it no longer grants administrative capabilities (creating viewers, minting share tokens, reading the audit log, changing settings) — those require the master account.
- **Push subscriptions can no longer point the server at internal addresses.** Subscription endpoints are validated by resolving the host and rejecting private/loopback/link-local addresses.
- **Media captured by the scheduled backup is now timestamped in UTC** like the realtime and import paths (it was previously written in the host's local time).
- **Realtime updates survive database blips.** The Postgres notification listener no longer leaks a connection on each reconnect and is retried correctly after a failed restart.
- Database-unavailable conditions (including "database is locked") now return 503 instead of 500, and chat-search wildcard characters are handled literally.

### Added
- Message-list API accepts `after_id` (newer-than cursor) and honors a lone `before_id` (older-than cursor) for jump-to-message windows.

### Changed
- **Loading a page of messages is dramatically cheaper** — reactions and reply previews are fetched in two batched queries per page instead of one-per-message (previously up to ~100 queries for a 50-message page, on an endpoint the viewer polls every few seconds). Opening a chat's statistics is cached briefly. Logs no longer include chat, topic, or message identifiers or message content.

### Upgrade note
- Migration `017` (adds an index for jump-to-message lookups) runs automatically on first start; it is idempotent and requires no action.

## [7.21.0] - 2026-07-14

### Fixed
- **Jumping to a message from the media gallery no longer snaps back to the latest messages** — clicking a media item loaded the correct history window and then the 3-second refresh immediately reset the view to the newest messages, so the target was never shown. The realtime refresh is now paused while you're viewing a jumped-to history window, and the "scroll to latest" button reliably returns you to live. ([#213](https://github.com/GeiserX/Telegram-Archive/issues/213), [#214](https://github.com/GeiserX/Telegram-Archive/pull/214))
- **Media is no longer silently lost on Synology encrypted (eCryptfs) shares** — such shares cap a filename at ~143 bytes (not the usual 255), so media with long original names — especially non-Latin (Cyrillic/CJK) — failed to write and was re-fetched from Telegram on every run forever. Filenames are now length-budgeted (byte-aware, extension preserved, non-Latin safe) to fit; the unique file-id prefix and extension are always kept, only the decorative part is shortened. ([#212](https://github.com/GeiserX/Telegram-Archive/issues/212), [#215](https://github.com/GeiserX/Telegram-Archive/pull/215))
- **A permanently-unwritable media file no longer taxes every backup run forever** — failed downloads are now retried a bounded number of times and then skipped with a logged count, instead of being re-fetched indefinitely.

### Added
- `MEDIA_MAX_FILENAME_BYTES` (default **143**) — usable filename-component byte budget for the media store. Raise to 255 on plain ext4/xfs/btrfs for longer decorative names; keep at 143 for Synology/eCryptfs encrypted shares.
- `MEDIA_MAX_DOWNLOAD_ATTEMPTS` (default **5**) — how many times a failing media download is retried before it is skipped (and surfaced as an aggregate count). Requesting a re-download resets the counter.

### Upgrade note
- Migration `016` (adds `media.download_attempts`) runs automatically on first start; it is idempotent and requires no action.

### Credits
- Thanks to [@625801](https://github.com/625801) for the detailed reports and reproductions behind #212 and #213.

## [7.20.0] - 2026-07-06

### Added
- **Chat folders back up their full membership** — Telegram folders can be defined by pinned chats and by category rules (all groups, all channels, all bots, contacts / non-contacts), not just an explicit chat list. The backup previously only recorded a folder's explicitly-included chats, so a folder built from pins or category rules ended up with no members — and after the 7.19.1 empty-folder fix, such folders disappeared from the viewer entirely. The backup now resolves each folder's effective membership against the chats you've archived: pinned + included chats (minus excluded ones) plus the category rules, so those folders show their archived chats again. Saved Messages (pinned or via the contacts rule) resolves correctly too. ([#208](https://github.com/GeiserX/Telegram-Archive/issues/208), [#210](https://github.com/GeiserX/Telegram-Archive/pull/210))

### Notes
- Folder membership matches Telegram's own precedence (explicit pins/includes always win; excludes and category rules follow). The "unread only" / "unmuted only" refinements some folders use depend on live notification state the archive doesn't store, so they aren't reconstructed — such a folder shows all chats of its category rather than being hidden. No configuration or migration is required.

## [7.19.1] - 2026-07-06

### Fixed
- **Empty folder tabs no longer clutter the viewer** — When you back up only a subset of your chats, the viewer's folder bar previously listed *every* Telegram folder, including folders none of whose chats were archived — clicking them showed nothing. Folders now appear only when they contain at least one backed-up chat, so the viewer reflects what was actually crawled rather than your full Telegram account. ([#208](https://github.com/GeiserX/Telegram-Archive/issues/208), [#209](https://github.com/GeiserX/Telegram-Archive/pull/209))

### Credits
- Thanks to [@sube32](https://github.com/sube32) for reporting the empty-folder display and the clear worked example that pinned down the intended behavior.

## [7.19.0] - 2026-07-04

### Added
- **Unseen-message badge** — When new messages arrive while you're scrolled up reading history, the jump-to-latest button now appears with a count badge (screen-reader labelled) instead of messages arriving silently off-screen. The count clears when you return near the bottom, jump manually, or switch views. ([#207](https://github.com/GeiserX/Telegram-Archive/pull/207))
- **Instant realtime rendering** — WebSocket-delivered messages now carry the sender's name and the downloaded media info, so they render fully immediately instead of appearing as a bare text bubble for up to a poll interval.
- **Gallery remembers your place** — Closing the shared-media gallery returns you to the exact scroll position and keyboard focus you had, instead of dropping you at the newest message with focus reset.

### Fixed
- **Realtime display stability** — Message ordering now matches the server contract exactly (`date` then `id`, parsed as UTC), fixing same-second messages rendering out of order and a latent local-timezone sort inconsistency near midnight/DST; realtime and polled rows are deduplicated by a type-safe key; WebSocket rows are filtered to the forum topic being viewed; and auto-scroll on arrival only happens when you're already near the bottom — with the full re-snap cascade for lazily-loading media. ([#207](https://github.com/GeiserX/Telegram-Archive/pull/207))
- **"Load older" pagination can no longer be corrupted** — The history cursor is now advanced only by real history page loads (monotonically older), so realtime arrivals, polling, jump-to-message windows, and media-gallery visits no longer break infinite scroll; the scroll observer is reconnected after the gallery unmounts and after jump-to-message rebuilds the list.
- **Jumping into old history no longer snaps back** — The poll's deletion detection is bounded to the window the server actually returned, fixing the jumped-to view being wiped (and the user yanked to the latest messages) within seconds, plus older loaded rows being falsely removed whenever a burst of new messages arrived.
- **Cross-view race conditions** — Fast chat/topic switching, typing in search, and jump-to-message can no longer splice another view's rows into the current one, wedge pagination for the session, or stall search with a stuck loading gate; all fetch paths now re-validate the active view after every await.
- **Expired sessions surface the login screen** — A 401 during scrolling or background polling now flips the viewer to the login page instead of silently retry-looping forever; repeated pagination failures pause infinite scroll with a console note instead of hammering a failing endpoint.
- **Idle efficiency** — Background polling on a quiet chat no longer re-sorts and re-renders the loaded history every 3 seconds: per-row sort keys are parsed once and cached, and poll merges write in place only when a field actually changed (measured: ~60ms of main-thread work per tick at 5,000 loaded messages down to ~0).

### Credits
- Thanks to [@charys117](https://github.com/charys117) for diagnosing and fixing the realtime display, history-cursor, and gallery-observer bugs in [#207](https://github.com/GeiserX/Telegram-Archive/pull/207) — the third quality contribution in a row, including fork-side image build validation before submission.

## [7.18.1] - 2026-07-02

### Fixed
- Re-release of 7.18.0: its Docker images were never published due to a release-packaging error (a stripped trailing newline failed the lint gate in the image builds). No code changes — 7.18.1 is the first shipped build of the 7.18.0 feature set below.

## [7.18.0] - 2026-07-02

### Added
- **Message edit history** — Edited messages now preserve their previous text versions in a new `message_versions` table (Alembic migration `015`). The viewer shows a clickable `edited(n)` marker that opens a lazy-loaded "Versions" drawer (Escape to close, screen-reader friendly), message lists include a `version_count` field, and a new authenticated endpoint `GET /api/chats/{chat_id}/messages/{message_id}/versions` serves the retained versions (newest first, up to 500). Version capture is idempotent (content-addressed by a change hash), race-safe, and best-effort — a history write can never break the archival of the message itself. Soft-deleted messages keep their history; hard deletes remove it. ([#206](https://github.com/GeiserX/Telegram-Archive/pull/206))
- Chat exports (`GET /api/chats/{chat_id}/export` and the `export` CLI) now include the preserved `message_versions`, streamed entry-by-entry so large edit histories don't inflate memory.

### Changed
- **⚠️ Breaking Change**: the `GET /api/chats/{chat_id}/export` response is now a JSON **object** — `{"chat": {id, type, title, username}, "messages": [...], "message_versions": [...]}` — instead of a top-level array of messages. Consumers that parsed the old array should read the `messages` key. The in-app "Download" button is unaffected.
- Message re-scans (backup, gap-fill, import) only replace archived text when the incoming copy carries an equal-or-newer `edit_date`, so older imports can no longer clobber newer edits; fully unchanged messages are skipped without any database write, keeping full re-backups fast on large archives.
- The Docker Publish workflow also rebuilds the backup image when `scripts/`, `pyproject.toml`, or `uv.lock` change, so entrypoint/migration-stamping changes always ship.

### Fixed
- Deletion/edit sync no longer treats every previously-edited message as changed on every pass (a timezone-aware vs naive comparison bug), removing spurious update round-trips.
- Re-backups no longer reset a message's pinned flag when the source data doesn't include pinning info.
- Real-time edit broadcasts fire only when the archive actually accepted the edit, so the viewer can't briefly display text the archive rejected as stale, and listener statistics distinguish applied edits from no-ops.

### Upgrade / rollback note
- Migration `015` runs automatically on first start. **Rolling back** to a ≤7.17.2 image after that requires stamping the database back first (`alembic downgrade 014` inside the running 7.18.0 container) — an older image does not know revision `015` and will refuse to start.

### Credits
- Thanks to [@charys117](https://github.com/charys117) for designing and contributing message edit-history preservation in [#206](https://github.com/GeiserX/Telegram-Archive/pull/206) — including the migration hygiene, the lazy viewer drawer, and pre-deployment validation on a live instance.

## [7.17.2] - 2026-06-28

### Fixed
- **Media downloads recover from transient "location unavailable" errors** — Telegram sometimes reports a media file's storage location as temporarily unavailable (`LOCATION_NOT_AVAILABLE`, or `LOCATION_INVALID`, on `upload.GetFile`). The backup now re-fetches the message for a fresh file reference/location and retries with exponential backoff; if the file is still unavailable after a few attempts, the item is left for the next scheduled run rather than failing outright. Telethon surfaces these as a generic `BadRequestError` (the code is preserved on the exception), so they previously fell through to a plain retry that could not recover a stale reference. The message-refresh call and per-download timeout were also hardened so they can no longer cancel a Telegram rate-limit (FloodWait) wait. ([#203](https://github.com/GeiserX/Telegram-Archive/pull/203), [#204](https://github.com/GeiserX/Telegram-Archive/issues/204))

### Credits
- Thanks to [@charys117](https://github.com/charys117) for reporting the production `LOCATION_NOT_AVAILABLE` failures — with detailed Telethon error-mapping evidence — and contributing the fix in [#203](https://github.com/GeiserX/Telegram-Archive/pull/203).

## [7.17.1] - 2026-06-25

### Fixed
- **Viewer image startup crash** — `Dockerfile.viewer` now bundles `src/message_utils.py`, which the viewer imports transitively via `src/db/adapter.py`. Without it the standalone viewer container failed to start with `ModuleNotFoundError: No module named 'src.message_utils'` (affected v7.16.0–v7.17.0). ([#201](https://github.com/GeiserX/Telegram-Archive/pull/201))

### Changed
- The viewer image now also rebuilds when `pyproject.toml`/`uv.lock`, `src/__init__.py`, `src/realtime.py`, or `src/message_utils.py` change, and the "Docker Publish Dev" workflow skips its build-and-push job for fork/Dependabot PRs (only same-repo PRs and manual runs publish the dev image).

### Credits
- Thanks to [@charys117](https://github.com/charys117) for the viewer-image hotfix in [#201](https://github.com/GeiserX/Telegram-Archive/pull/201).

## [7.17.0] - 2026-06-25

### Added
- **Forum topics appear immediately** — Topic lists for forum/Topics-mode groups are now fetched up front, at the start of each chat's backup, instead of only at the end of a full run. Large, media-heavy forums no longer show "0 topics" while their media is still downloading; topics show up within seconds and message counts fill in as the backup progresses. ([#200](https://github.com/GeiserX/Telegram-Archive/issues/200))
- **"Backup in progress" indicator** — The Backup Statistics panel shows a live indicator while a backup run is active, so it's clear when the figures are still being collected rather than final.
- **"View all messages" for forums without topics** — When a forum group has no topics recorded yet, the viewer now offers a direct link to browse the chat's messages instead of a dead-end "No topics found".

### Changed
- **Storage statistic reflects actual disk usage** — The "Storage" figure is now measured from on-disk files (`du`-style, counting deduplicated `_shared` blobs once) rather than summing recorded media sizes, so it matches real disk consumption. Sizes are labeled with correct binary units (GiB/MiB/TiB).
- Forum-topic fetching now paginates beyond 100 topics and retries on FloodWait, so large forums are captured fully.

### Fixed
- Forum/Topics-mode groups showing "0 topics" in the web viewer during long, media-heavy backups. ([#200](https://github.com/GeiserX/Telegram-Archive/issues/200))

### Credits
- Thanks to [@1235789gzy1](https://github.com/1235789gzy1) for reporting the forum-topic display and storage-statistic issues in [#200](https://github.com/GeiserX/Telegram-Archive/issues/200).

## [7.16.0] - 2026-06-25

### Added
- **Soft deletion mode** — New `DELETION_MODE` (`hard` | `soft`, default `hard`) controls how Telegram deletions are handled, both for the real-time listener (`LISTEN_DELETIONS=true`) and the batch sync (`SYNC_DELETIONS_EDITS=true`). `hard` keeps the legacy behavior (remove the archived message); `soft` keeps the original message and marks it deleted, showing a `deleted` label in the viewer (and `edited deleted` for an edited-then-deleted message). Soft-deleted messages are retained in the archive — they stay counted in statistics and remain searchable. Adds `messages.is_deleted` / `messages.deleted_at` via Alembic migration `014`; reprocessing, gap-fill, and retries preserve the soft-delete marker, and the deletion write retries on a locked database. ([#199](https://github.com/GeiserX/Telegram-Archive/pull/199))

### Credits
- Thanks to [@charys117](https://github.com/charys117) for contributing soft-deletion mode in [#199](https://github.com/GeiserX/Telegram-Archive/pull/199).

## [7.13.0] - 2026-06-04

### Added
- **Per-file parallel chunked downloads** (opt-in, default OFF) — Large files can now be split into chunks fetched concurrently over several connections to the file's datacenter and reassembled on disk, lifting the ~10 MB/s single-stream throughput cap on fast links. Controlled by `PARALLEL_DOWNLOAD_ENABLED` (default `false`), `PARALLEL_DOWNLOAD_MIN_SIZE_MB` (default `20`), `PARALLEL_DOWNLOAD_CONNECTIONS` (clamped 2–8, default `4`), and `PARALLEL_DOWNLOAD_PART_SIZE_KB` (one of 4/8/16/32/64/128/256/512, default `512`). Photos and files below the size threshold always stay single-stream. Each chunk is written at its exact offset with full coverage verified before finalize; any chunk failure cancels the rest, removes the partial file, and falls back transparently to a single stream. FloodWait flows through the existing retry budget, and peak extra memory is bounded at roughly `CONNECTIONS × PART_SIZE_KB`. Applies to the scheduled backup path only. ([#183](https://github.com/GeiserX/Telegram-Archive/issues/183))

### Credits
- Thanks to [@smbdspk](https://github.com/smbdspk) for proposing per-file parallel downloads in [#183](https://github.com/GeiserX/Telegram-Archive/issues/183).

## [7.12.0] - 2026-06-02

### Added
- **Configurable download timeout** — Media downloads are now wrapped in `asyncio.wait_for` with a `DOWNLOAD_TIMEOUT_SECONDS` budget (default `3600`, `0` disables), so a single stalled download can no longer hang a backup indefinitely.
- **Tunable backoff for transient errors** — `BACKOFF_MIN_SECONDS` and `BACKOFF_MAX_SECONDS` control exponential backoff with jitter for FloodWait and transient network retries, and `FLOOD_WAIT_LOG_THRESHOLD` tunes how chatty FloodWait logging is.

### Fixed
- **Transient network errors no longer abort one-shot API calls** — `call_with_flood_retry` now retries `TimeoutError`/`ConnectionError`/`OSError`/`RPCError` with bounded exponential backoff, while still re-raising terminal errors (FloodWait, FileReferenceExpired, ChannelPrivate, ChatForbidden, UserBanned) immediately.
- **Expired file references are refreshed mid-download** — Downloads that hit `FileReferenceExpiredError` now re-fetch the message and retry instead of failing the media.
- **Concurrent symlink creation is race-safe** — Deduplicated media symlinks tolerate `EEXIST` from concurrent tasks instead of crashing.
- **`upsert_user` and `insert_media` retry on locked DB** — Both now use `@retry_on_locked()` for resilience under concurrent SQLite access.
- **Windows-friendly auth help** — `setup_auth` no longer calls `os.getuid()`/`os.getgid()` unconditionally.

### Credits
- Thanks to [@smbdspk](https://github.com/smbdspk) for the download-resilience work in [#180](https://github.com/GeiserX/Telegram-Archive/pull/180).

## [7.10.10] - 2026-05-24

### Fixed
- **Viewer login page renders again** — Fixed a Vue setup-time crash from the media gallery code that initialized `showMediaGallery` after a watcher referenced it. The crash mounted the app as an empty page before the user/password login form could render.

## [7.10.0] - 2026-05-23

### Added
- **Media Gallery**: Dedicated per-chat media page with grid view for photos/videos, list view for voice messages and files
- **Media API**: New endpoints `GET /api/chats/{id}/media` and `GET /api/chats/{id}/media/counts` for paginated media browsing
- **Thumbnail pre-generation**: Thumbnails are now generated during backup for instant gallery loading
- **Thumbnail concurrency limit**: Semaphore prevents memory exhaustion when loading large grids
- **Database index**: New composite index `idx_media_chat_type(chat_id, type)` for efficient media type filtering

## [7.7.0] - 2026-04-29

### Security

- **Viewer now fails closed when credentials are missing** — If `VIEWER_USERNAME`/`VIEWER_PASSWORD` are not configured, the HTTP API and WebSocket endpoint reject access unless `ALLOW_ANONYMOUS_VIEWER=true` is explicitly set.
- **Restricted media access is enforced consistently** — Media, thumbnails, avatars, and non-chat folders now share centralized chat ACL checks, preventing restricted users from reading `_shared` files or unrelated chat media.
- **No-download users can no longer fetch original or thumbnail bytes** — Accounts and share tokens with `no_download=true` receive metadata only; direct original media and generated thumbnail URLs return 403, while UI avatars remain available.
- **Internal push events require a secret off-loopback** — `/internal/push` requires `INTERNAL_PUSH_SECRET` for non-loopback/private-network callers, reducing spoofing risk between co-located containers.
- **WebSocket upgrades validate origin** — Cross-origin WebSocket connections must be same-origin or explicitly allowed by `CORS_ORIGINS`.
- **Non-interactive auth hash files are owner-only** — Persisted `phone_code_hash` sidecar files are now created with `0600` permissions.

### Fixed

- **Scheduled backups no longer overlap** — The scheduler uses a backup lock so initial and cron-triggered jobs cannot run concurrently.
- **FloodWait handling is explicit and bounded** — One-shot Telegram API calls now retry through shared helpers and abort instead of sleeping when Telegram asks for waits above `MAX_FLOOD_WAIT_SECONDS`.
- **FloodWait env parsing is resilient** — Invalid `MAX_FLOOD_RETRIES` and `MAX_FLOOD_WAIT_SECONDS` values fall back to safe defaults instead of crashing imports.
- **Media downloads finalize atomically** — Temporary `.part` files are moved into place only when an actual file exists, preserving Telethon-selected extensions and avoiding bogus stored paths.
- **Telegram contact, geo, and poll media are metadata-only** — These message types no longer trigger file download attempts.
- **Database URL precedence is consistent** — Entrypoint migrations and realtime notifier/listener mode detection now honor `DATABASE_URL` before `DB_TYPE`, including `postgres://`, `postgresql://`, `postgresql+asyncpg://`, and SQLite URLs.
- **Database migration coverage includes app-state tables** — SQLite-to-PostgreSQL migration now includes viewer accounts, sessions, tokens, folders, forum topics, push subscriptions, and settings.
- **Share token URLs avoid query-string leakage** — Generated links use `#token=` fragments and preserve subpath deployments.

### Changed

- **Deletion listening is safer by default** — `LISTEN_DELETIONS` now defaults to `false` so archives do not mirror Telegram deletions unless explicitly configured.
- **Docker examples pin the 7.7.0 release** — Compose and README snippets now reference `drumsergio/telegram-archive:7.7.0` and `drumsergio/telegram-archive-viewer:7.7.0`.
- **Viewer compose binds to localhost by default** — The example viewer service binds `127.0.0.1:8000:8000` and documents reverse-proxy/auth requirements before public exposure.
- **CI and release checks are stricter** — Docker publish workflows run ruff and pytest before publishing, shellcheck tracks `main`, Docker Hub description sync covers both images, and release checks match the documented local test command.

### Documentation

- **Viewer authentication setup is documented** — README and `.env.example` now show required viewer credentials and the explicit anonymous opt-in.
- **Chat include filters are documented as allow-lists** — Examples now correctly show `CHAT_TYPES=groups,channels` when including one specific channel alongside groups.
- **Operational safety docs were refreshed** — README and `.env.example` now describe deletion mirroring, flood-wait controls, proxy header trust, and internal push secrets.

### Tests

- Added regression coverage for fail-closed viewer auth, no-download media restrictions, thumbnail ACLs, WebSocket subscription filtering, internal push auth, scheduler locking, flood-wait aborts, atomic downloads, `DATABASE_URL` behavior, non-interactive auth hash reuse, and migration model enumeration.

## [7.6.4] - 2026-04-25

### Fixed

- **Improved General topic test suite** — Renamed unprofessional test data, removed redundant `@pytest.mark.asyncio` decorators (project uses `asyncio_mode = "auto"`), converted setup to a proper pytest fixture, and added edge case tests for nonexistent topics, `topic_id=0`, and topic+search filter interaction. Contributed by @tondeaf in #122 (follow-up).

## [7.6.3] - 2026-04-25

### Fixed

- **Edit notifications no longer silently dropped on long messages** — The 500-char truncation guard only protected `data["message"]["text"]` (new_message path), leaving `data["new_text"]` (edit path) unprotected. A 4096-char emoji edit could produce a 16KB payload exceeding PostgreSQL's 8KB NOTIFY limit, causing a silent `pg_notify` error. Both paths are now truncated via a shared `_truncate_notify_data()` helper. (#123 follow-up)
- **Use `pg_notify()` with bound parameters for PostgreSQL NOTIFY** — Replaces f-string SQL interpolation that was vulnerable to asyncpg `$N` placeholder parsing and fragile manual single-quote escaping. Contributed by @tondeaf in #123.
- **Push secret comparison is now timing-safe** — `/internal/push` endpoint used `!=` for bearer token comparison; switched to `secrets.compare_digest()` consistent with the rest of the auth layer.
- **Test assertions use stable `TextClause.text` attribute** — Replaced `str(stmt)` with `stmt.text` for SQLAlchemy SQL assertions, avoiding reliance on undocumented `__str__` behavior.

## [7.6.2] - 2026-04-25

### Fixed

- **FloodWaitError no longer crashes `get_dialogs()` or `get_me()`** — PR #124 set `flood_sleep_threshold=0` globally but only wrapped 2 of ~20 API call sites. The unwrapped `get_dialogs()` and `get_me()` calls could crash the entire backup or prevent startup. Both are now wrapped with bounded flood-wait retry logic.
- **Negative `e.seconds` from Telegram no longer causes zero-delay retry storms** — Sleep duration is now clamped to `max(0, ...)` on both the iterator wrapper and the new one-shot retry helper.
- **Invalid `FLOOD_WAIT_LOG_THRESHOLD` env var no longer crashes mid-backup** — Bare `int()` parsing replaced with defensive `try/except` that falls back to the default of 10 seconds.
- **`iter_messages_with_flood_retry` now rejects `reverse=False`** — The resume tracking (`max(resume_from, msg.id)`) is only correct for ascending iteration. A `ValueError` is now raised if `reverse=True` is not passed, preventing silent data corruption from future misuse.
- **Documented `FLOOD_WAIT_LOG_THRESHOLD`** — Added to `.env.example` alongside the other logging variables.

## [7.6.1] - 2026-04-19

### Fixed

- **Forwarded media from private channels no longer creates broken placeholders** — When a message forwarded from a private channel contains a document with an inaccessible file reference (`media.document=None`), `_get_media_type()` now correctly returns `None` instead of `"document"`. Previously this caused a broken `telegram_file_id` of `"None"`, a failed download attempt, and a misleading "Will download on next backup" placeholder that would never resolve. Applies to both scheduled backup and real-time listener (#125)

## [7.6.0] - 2026-04-18

### Added

- **Topic filtering for forum supergroups** — New `SKIP_TOPIC_IDS` environment variable to exclude specific topics from backup while keeping the rest of the chat. Format: `chat_id:topic_id,...`. Works in both scheduled backup and real-time listener flows (#117)

### Fixed

- **Dangling dedup symlinks no longer cause infinite redownload loops** — When `DEDUPLICATE_MEDIA` is enabled and `VERIFY_MEDIA` runs, dangling symlinks (where the target was renamed by Telethon) are now detected via `os.path.lexists()` instead of `os.path.exists()`, which follows symlinks. The download return value is now captured to use the actual on-disk filename for symlink targets. Stale symlinks are removed before recreation to prevent `Errno 17` (file exists) errors. Applies to both scheduled backup and real-time listener (#115)

## [7.5.0] - 2026-04-13

### Added

- **SOCKS5 proxy support** — Route all Telegram connections through a SOCKS5 proxy, useful in regions where Telegram is blocked or behind corporate firewalls. New env vars: `TELEGRAM_PROXY_TYPE`, `TELEGRAM_PROXY_ADDR`, `TELEGRAM_PROXY_PORT`, `TELEGRAM_PROXY_USERNAME`, `TELEGRAM_PROXY_PASSWORD`, `TELEGRAM_PROXY_RDNS` (#104)
- **Validation hardening** — Port range (1-65535), username/password pairing, boolean RDNS parsing, and case-insensitive proxy type
- **Dependency** — Added `python-socks[asyncio]>=2.7.1` (required by Telethon for SOCKS5 transport)

### Security

- **Proxy endpoint details** — Proxy configuration logged at DEBUG (not INFO) to avoid exposing infrastructure topology

### Contributors

- Thanks to [@samnyan](https://github.com/samnyan) for the proxy feature contribution!

## [7.4.2] - 2026-03-31

### Fixed

- **Listener shutdown KeyError** — `_log_stats()` referenced non-existent keys from `MassOperationProtector.get_stats()`. A clean shutdown would raise `KeyError`. Fixed to use actual keys (`rate_limits_triggered`, `operations_blocked`, `chats_rate_limited`)
- **Pin/unpin realtime** — Full pipeline now works end-to-end: listener emits `PIN` -> notifier delivers -> `handle_realtime_notification()` forwards to WebSocket -> browser reloads pinned messages. Previously the relay in `main.py` was missing
- **pyproject.toml version sync** — Was stuck at `7.2.0` since v7.2.0. Now synced with `__init__.py` at `7.4.2`
- **WebSocket subscribe ACL** — Server now sends `subscribe_denied` (instead of `subscribed`) when a restricted user attempts to subscribe to a chat outside their allowed list

## [7.4.1] - 2026-03-31

### Security

- **Avatar ACL bypass** — Restricted users can no longer access avatars outside their allowed chats. `serve_media()` and `serve_thumbnail()` now extract `chat_id` from avatar filenames and enforce per-chat scoping
- **Push endpoint spoofing** — `/internal/push` now supports an optional `INTERNAL_PUSH_SECRET` env var as a bearer token. Prevents co-tenant containers from spoofing live events
- **Reaction recovery data loss** — `insert_reactions()` now retries ALL reactions after a sequence reset, not just the row that triggered the duplicate-key error
- **Push unsubscribe ownership** — `POST /api/push/unsubscribe` is now scoped to the requesting user's `username`, preventing cross-user endpoint removal

### Added

- **`INTERNAL_PUSH_SECRET` env var** — Optional shared secret for `/internal/push` endpoint in multi-tenant Docker environments

## [7.4.0] - 2026-03-31

### Security

- **XSS fix** — `linkifyText()` now percent-encodes raw `"` and `'` in URLs before inserting into `href` attributes

### Fixed

- **Stats filter** — Fixed JSON string-key vs `int` type mismatch that caused per-chat filtering to silently fail. Also removes `media_files`/`total_size_mb` for restricted users
- **Deletion path** — Unknown-chat deletions now resolve the chat ID from DB first, apply rate limiting, skip ambiguous message IDs, and send viewer notifications
- **Folders** — Restricted users no longer see empty folder names/emoticons for folders with 0 accessible chats
- **Push endpoint** — `/internal/push` accepts loopback + RFC1918/Docker private IPs to support split-container SQLite mode

### Changed

- **`delete_message_by_id_any_chat()` replaced** — Replaced by `resolve_message_chat_id()` in the database adapter. The old method deleted from ALL chats with a matching message ID; the new approach resolves to a single chat first and skips ambiguous cases

## [7.3.2] - 2026-03-26

### Fixed

- **Album caption display** — Captions now display correctly for album posts with grouped messages in the viewer

### Contributors

- Thanks to [@vadimvolk](https://github.com/vadimvolk) for the contribution!

## [7.3.1] - 2026-03-25

### Fixed

- **Skip `get_dialogs()` in whitelist mode** — Prevents backup from hanging when `CHAT_IDS` whitelist is configured, by skipping the full dialog enumeration that is unnecessary in whitelist mode (#96)

## [7.3.0] - 2026-03-15

### Added

- **Gap-fill recovery** — Detects gaps in message ID sequences using SQL `LAG()` window function and recovers skipped messages from Telegram API automatically. Available as CLI subcommand (`fill-gaps --chat-id --threshold`) and scheduler option (`FILL_GAPS=true`). Respects all backup config rules
- **Token URL auto-login** — Shareable links with `?token=XXX` parameter for direct viewer access. Token is stripped from URL after login via `history.replaceState`
- **@username display** — Usernames now shown in chat list and message headers
- **Shareable link generation UI** — New controls in admin panel for generating share links

## [7.2.1] - 2026-03-13

### Fixed

- **Login with unreachable database** — Login endpoint now falls through to master env var credentials instead of returning a generic "Unexpected error". Viewer-only users see a clear "Database temporarily unavailable" message (HTTP 503)
- **All data endpoints** — Connection errors now return HTTP 503 "Database temporarily unavailable" instead of generic HTTP 500
- **Audit log resilience** — Audit log writes in the login flow are wrapped in try/except so they never crash the response

### Added

- **Health endpoint** — `GET /api/health` returns `{"status": "ok", "database": "connected"}` (200) or `{"status": "degraded", "database": "unreachable"}` (503). Useful for Docker healthchecks and monitoring
- **Global exception handler** — Catches unhandled DB connection errors across all endpoints and returns 503

## [7.2.0] - 2026-03-10

### Added

- **Share tokens** — Admins can create link-shareable tokens scoped to specific chats. Recipients authenticate via token without needing an account. Tokens support expiry dates, revocation, and use tracking
- **Download restrictions** — `no_download` flag on both viewer accounts and share tokens. Restricted users can still view media inline but cannot explicitly download files or export chat history. Download buttons hidden in the UI for restricted users
- **On-demand thumbnails** — WebP thumbnail generation at whitelisted sizes (200px, 400px) with disk caching under `{media_root}/.thumbs/`. Includes Pillow decompression bomb protection and path traversal guards
- **App settings** — Key-value `app_settings` table for cross-container configuration, with admin CRUD endpoints
- **Audit log improvements** — Action-based filtering in admin panel (prefix match for suffixed events like `viewer_updated:username`), token auth events tracked (`token_auth_success`, `token_auth_failed`, `token_created`, etc.)
- **Admin chat picker metadata** — Chat picker now returns `username`, `first_name`, `last_name` for better display
- **Token management UI** — New "Share Tokens" tab in admin panel with create, revoke, and delete controls. Plaintext token shown once at creation with copy button
- **Token login UI** — Login page has a "Share Token" tab for token-based authentication

### Security

- **Token revocation enforced on active sessions** — Revoking, deleting, or changing scope/permissions of a share token immediately invalidates all sessions created from that token. Sessions track `source_token_id` for precise invalidation
- **Session persistence includes restrictions** — `no_download` and `source_token_id` are now persisted in `viewer_sessions` table, surviving container restarts. Previously `no_download` was lost after restart, silently granting download access
- **Export endpoint respects no_download** — The `GET /api/chats/{chat_id}/export` endpoint now returns 403 for restricted users

### Fixed

- **Create viewer passes all flags** — `is_active` and `no_download` from the admin form are now correctly passed through to `create_viewer_account()`. Previously both flags were silently ignored on creation
- **Token expiry timezone handling** — Frontend now converts local datetime to UTC ISO before sending to the backend, fixing early/late expiry for non-UTC admins
- **Audit filter matches suffixed actions** — Filter now uses prefix matching so "viewer_updated" catches "viewer_updated:username"
- **Migration stamping checks all artifacts** — Entrypoint now checks `viewer_tokens`, `app_settings`, AND `viewer_accounts.no_download` before stamping migration 010 as complete

### Changed

- **Migration 010** — Consolidated idempotent migration creates `viewer_tokens`, `app_settings` tables and adds `no_download` column to `viewer_accounts`. Also adds `no_download` and `source_token_id` columns to `viewer_sessions`
- **Entrypoint stamping** — Updated both PostgreSQL and SQLite stamping blocks to detect all migration 010 artifacts
- **Dockerfile.viewer** — Added Pillow system dependencies (libjpeg, libwebp) for thumbnail generation
- **Version declarations** — `pyproject.toml` and `src/__init__.py` both set to 7.2.0
- **SECURITY.md** — Added 7.x.x as a supported version
- **pyproject.toml** — Added `viewer` optional dependency group for Pillow

## [7.1.7] - 2026-03-08

### Fixed

- **Missing `beautifulsoup4` in Docker image** — `beautifulsoup4` was declared in `pyproject.toml` but missing from `requirements.txt` (used by Docker builds), causing `No module named 'bs4'` when running HTML imports

## [7.1.6] - 2026-03-08

### Fixed

- **Idempotent migrations 007-009** — When `create_all()` runs before Alembic (fresh SQLite databases), tables and columns may already exist. Migrations now inspect the schema before altering, preventing "duplicate column name: username" crashes on upgrade. Fixes #81

## [7.1.5] - 2026-03-08

### Fixed

- **Duplicate messages in real-time viewer** — Race condition in 3-second polling (`checkForNewMessages`) allowed concurrent async calls to both add the same message. Added concurrency guard and deduplication
- **Missing `chat_id` in WebSocket broadcast** — The `new_message` payload was missing `chat_id`, making client-side real-time message insertion a silent no-op. Messages only appeared via polling
- **WebSocket new message handler deduplication** — Added `messages.some()` check to prevent duplicates when both WebSocket and polling deliver the same message

## [7.1.4] - 2026-03-05

### Security

- **Media path injection hardening** — Early rejection of `..` traversal and absolute paths before filesystem operations. Uses `resolve(strict=True)` to prevent TOCTOU race conditions with symlinks. Existing `is_relative_to` check retained as defense-in-depth (CodeQL alerts #12, #13, #14)

## [7.1.3] - 2026-03-05

### Fixed

- **Alembic stamping detects all migrations** — The entrypoint's pre-Alembic database stamping logic now detects migrations 008 (`push_subscriptions.username` column) and 009 (`viewer_sessions` table). Previously it only checked up to 007, causing `CREATE TABLE` failures when `Base.metadata.create_all()` had already created newer tables (e.g. SQLite containers crash-looping on `viewer_accounts already exists`)

## [7.1.2] - 2026-03-05

### Fixed

- **Two-tier session protection** — Replaces the single-backup approach from v7.1.1 with a robust two-tier system:
  - **Golden backup** (`.session.authenticated`) — only written after a successful login, guarantees a known-good recovery point that crash-loops can never corrupt
  - **Pre-connect snapshot** (`.session.bak`) — taken before every connect attempt as a secondary fallback
  - On auth failure, restores from golden backup first, then snapshot. Prevents Telethon's silent DH key renegotiation from permanently destroying authenticated sessions during crash-loops.
  - Uses raw `sqlite3` to verify `auth_key` presence before deciding whether to back up or restore, avoiding false positives from empty/corrupted session files
  - Flushes WAL checkpoint before creating golden backup to ensure file completeness

## [7.1.1] - 2026-03-05

### Added

- **Non-interactive auth script** — `scripts/auth_noninteractive.py` for authenticating Telegram sessions without a TTY (useful for SSH automation, CI pipelines)

### Fixed

- **Session file protection** — Telethon session files are now backed up before each connect attempt. If the container crash-loops (e.g. due to database permission errors), the authenticated session is preserved and restored instead of being overwritten with an empty one
- **Duplicate session_path assignment** in config.py removed

## [7.1.0] - 2026-03-05

### Added

- **Persistent sessions** — Viewer sessions now survive container restarts. Sessions are backed by a `viewer_sessions` database table with an in-memory write-through cache for zero-latency lookups. On startup, active sessions are restored from the database so users stay logged in across restarts, Docker updates, and server reboots. Closes [#84](https://github.com/GeiserX/Telegram-Archive/issues/84).
  - **Alembic migration 009** — Creates `viewer_sessions` table (auto-applied on container startup for both SQLite and PostgreSQL)
  - Graceful degradation: if the database is unavailable, sessions fall back to in-memory only (same behavior as v7.0.x)

### Security

- **Corrupted chat permissions denial** — Sessions with corrupted `allowed_chat_ids` JSON now deny access instead of silently granting access to all chats

## [7.0.3] - 2026-02-27

### Added

- **Viewer-only mode** — When a reverse proxy sets `X-Viewer-Only: true`, master/admin login and all admin API endpoints are blocked. Allows sharing the same backend instance across domains with different access levels.

### Fixed

- **Chat names in admin panel** — Private chats now show `first_name last_name` instead of numeric IDs in the chat picker and viewer list
- **Viewer list shows chat names** — The viewer account list now displays assigned chat titles instead of just a count

## [7.0.2] - 2026-02-27

### Security

- **Per-user push notifications** — Push subscriptions now store the subscriber's `username` and `allowed_chat_ids`. Notifications are only sent to users who have access to the chat where the message was posted. Prevents restricted viewers from receiving push notifications for chats outside their whitelist.
- **Alembic migration 008** — Adds `username` and `allowed_chat_ids` columns to `push_subscriptions` table

### Fixed

- **Stale template cache** — Index HTML now served with `Cache-Control: no-cache, must-revalidate` to prevent browsers from serving outdated templates after upgrades

## [7.0.1] - 2026-02-27

### Fixed

- **Stale template cache** — Added `Cache-Control: no-cache, must-revalidate` header to index.html to prevent browsers from serving stale templates after version upgrades

## [7.0.0] - 2026-02-27

### Added

- **Multi-user viewer access control** — Viewer accounts with per-user chat whitelists. Master (env var) account manages viewer accounts via admin UI. Each viewer sees only their assigned chats across all endpoints and WebSocket. Backward compatible: existing single-user setups work unchanged.
  - `POST /api/admin/viewers` — Create viewer account with username, password, allowed chat IDs
  - `PUT /api/admin/viewers/{id}` — Update viewer account (invalidates sessions)
  - `DELETE /api/admin/viewers/{id}` — Delete viewer account
  - `GET /api/admin/audit` — Paginated audit log
- **Admin settings panel** — Gear icon in sidebar (master only) opens account management UI with viewer CRUD, multi-select chat picker, and activity log
- **Session-based authentication** — Random session tokens replace deterministic PBKDF2 token. Enables real logout, session invalidation, and per-user session limits (max 10)
- **Login rate limiting** — 15 attempts per IP per 5 minutes to prevent brute-force attacks
- **Audit logging** — All login attempts (success/failure), admin actions, and logouts are recorded with IP address and user agent
- **Logout endpoint** — `POST /api/logout` invalidates session and clears cookie (works for both master and viewer)
- **Alembic migration 007** — Creates `viewer_accounts` and `viewer_audit_log` tables

### Security

- **Authenticated media serving** — `/media/*` now requires authentication and validates per-user chat permissions. Previously served via unauthenticated `StaticFiles` mount
- **Path traversal protection** — Media endpoint validates resolved paths stay within the media directory
- **XSS fix** — `linkifyText()` now escapes HTML entities before linkifying URLs, preventing script injection via message text
- **Constant-time token comparison** — All credential comparisons use `secrets.compare_digest`
- **LIKE wildcard escaping** — Search queries no longer treat `%` and `_` as SQL wildcards
- **Generic error messages** — 500 responses no longer leak internal exception details
- **WebSocket per-user enforcement** — Broadcasts now enforce per-connection `allowed_chat_ids`, preventing restricted viewers from receiving messages from unauthorized chats
- **Push notification chat access** — `/api/push/subscribe` validates `chat_id` against user permissions before allowing subscription
- **Media chat-level authorization** — `/media/*` endpoint checks that the requested file belongs to a chat the user has access to
- **Trusted proxy rate limiting** — `X-Forwarded-For` is only trusted from private/Docker IPs, preventing header spoofing to bypass rate limits
- **Stats refresh restricted** — `/api/stats/refresh` now requires master role (was accessible to all authenticated users)
- **Internal push hardened** — `/internal/push` no longer accepts requests when `client_host` is `None`
- **Master username collision** — Creating a viewer account with the same username as the master is rejected

### Changed

- **Auth check endpoint** — `/api/auth/check` now returns `role` ("master"/"viewer") and `username` fields
- **Per-user chat filtering** — All API endpoints and WebSocket subscriptions respect viewer-level `allowed_chat_ids`
- **WebSocket auth** — Validates session cookie during upgrade handshake and enforces per-user chat access

### Contributors

- Thanks to [@PhenixStar](https://github.com/PhenixStar) for the initial concept and discussion in [PR #80](https://github.com/GeiserX/Telegram-Archive/pull/80)

## [6.5.0] - 2026-02-27

### Added

- **Import Telegram Desktop chat exports** — New `telegram-archive import` CLI command reads Telegram Desktop exports (`result.json` + media folders) and inserts them into the database. Imported chats appear in the web viewer like any other backed-up chat. Supports both single-chat and full-account exports. Closes [#81](https://github.com/GeiserX/Telegram-Archive/issues/81).
  - `--path` — Path to export folder containing `result.json`
  - `--chat-id` — Override chat ID (marked format)
  - `--dry-run` — Validate without writing to DB or copying media
  - `--skip-media` — Import only messages/metadata
  - `--merge` — Allow importing into a chat that already has messages
- Handles text messages, photos, videos, documents, voice messages, stickers, and service messages (pins, group actions, etc.)
- Forwards, replies, and edited messages are preserved with full metadata
- Media files are copied into the standard media directory structure

## [6.4.0] - 2026-02-27

### Added

- **`bots` chat type** — New `bots` option for `CHAT_TYPES` to back up bot conversations. Previously, bot chats were silently skipped because they didn't match any chat type (`private`, `groups`, `channels`). Add `bots` to your `CHAT_TYPES` to include them. Bots share `PRIVATE_INCLUDE/EXCLUDE_CHAT_IDS` lists for per-type filtering. Backward compatible — existing configs without `bots` are unaffected.

## [6.3.2] - 2026-02-17

### Fixed

- **Empty chat blank screen** — Chats with no backed-up messages now show a "No messages backed up for this chat yet" empty state instead of a blank screen. Fixes [#78](https://github.com/GeiserX/Telegram-Archive/issues/78).

## [6.3.1] - 2026-02-16

### Fixed

- **Backup resume after crash/restart** — `sync_status` is now updated after every `CHECKPOINT_INTERVAL` batch inserts (default: 1) instead of only at the end of each chat. On crash or power outage, backup resumes from the last committed batch rather than re-fetching all messages for the current chat. Fixes [#76](https://github.com/GeiserX/Telegram-Archive/issues/76).
- **Reduced memory usage on large chats** — Removed in-memory accumulation of all messages per chat; only the current batch is held in memory.

### Added

- **`CHECKPOINT_INTERVAL` environment variable** — Controls how often backup progress is saved (every N batch inserts). Default: `1` (safest). Higher values reduce database writes but increase re-work on crash.

### Refactored

- **Batch commit logic extracted** — Duplicated batch insert code consolidated into `_commit_batch()` helper method.

## [6.3.0] - 2026-02-16

### Added

- **Skip media downloads for specific chats** — New `SKIP_MEDIA_CHAT_IDS` environment variable to skip media downloads for selected chats while still backing up message text. Useful for high-volume media chats where you only need text content. Messages, reactions, and all other data are still fully backed up.
- **Automatic media cleanup for skipped chats** — When `SKIP_MEDIA_DELETE_EXISTING` is `true` (default), existing media files and database records are deleted for chats in the skip list, reclaiming disk space. Set to `false` to keep previously downloaded media while skipping future downloads.
- **Per-chat media control in real-time listener** — The listener now respects `SKIP_MEDIA_CHAT_IDS`, skipping media downloads for new incoming messages in skipped chats.

### Fixed

- **Freed-bytes reporting for deduplicated media** — Media cleanup now correctly reports freed bytes: symlink removals (from deduplicated media) no longer inflate the freed storage count. Only actual file deletions count toward reclaimed space.
- **Empty media directories cleaned up** — After media cleanup, empty per-chat media directories are automatically removed.

### Changed

- **Media cleanup runs once per session** — The cleanup check for skipped chats now uses a session-level cache, avoiding redundant database queries on subsequent backup cycles.

### Contributors

- [@Farzadd](https://github.com/Farzadd) — Initial implementation of `SKIP_MEDIA_CHAT_IDS` ([#74](https://github.com/GeiserX/Telegram-Archive/pull/74))

## [6.2.16] - 2026-02-15

### Fixed

- **Messages intermittently fail to load when clicking chats** — Race condition in `selectChat`: if a previous message load was still in-flight (from another chat, scroll pagination, or auto-refresh), the `loading` gate caused `loadMessages()` to silently return without fetching. Added a version counter to invalidate stale requests and reset the loading gate on chat switch. Also fixes stale auto-refresh results from a previous chat bleeding into the current view.

## [6.2.15] - 2026-02-15

### Fixed

- **Chat search broken (silent 422 error)** — The search bar sent `limit=1000` but the API enforced `le=500`, causing FastAPI to reject every search request with a 422 validation error. The frontend silently swallowed the error, making search appear to return no results. Raised the API limit to 1000 to match the frontend.
- **Chat search ignored in DISPLAY_CHAT_IDS mode** — When `DISPLAY_CHAT_IDS` was configured, the search query was never passed to the database, so typing in the search bar had no effect on the displayed chats.

## [6.2.14] - 2026-02-13

### Fixed

- **PostgreSQL migrations silently rolled back** — The advisory lock used to serialize concurrent migrations was acquired before Alembic's `context.configure()`, triggering SQLAlchemy's autobegin. Alembic detected this as an external transaction and skipped its own transaction management, so DDL changes (new columns, tables) were never committed. Switched to `pg_advisory_xact_lock()` inside the transaction block so Alembic properly commits. Fixes [#70](https://github.com/GeiserX/Telegram-Archive/issues/70).

## [6.2.13] - 2026-02-11

### Fixed

- **Push notifications requiring re-enable** — Push subscriptions can expire (browser push service decides when), causing notifications to silently stop working. The viewer now auto-resubscribes on page load when the browser permission is still granted but the subscription was lost. A `localStorage` flag remembers the user's opt-in preference across subscription losses.
- **Push subscription renewal while tab closed** — Added `pushsubscriptionchange` handler in the service worker so the browser can auto-renew the push subscription even when no tab is open, keeping notifications working indefinitely.

### Changed

- **Refactored push subscription sync** — Extracted `syncSubscriptionToServer()` helper to share logic between initial subscribe, auto-resubscribe, and subscription renewal flows.

## [6.2.12] - 2026-02-09

### Fixed

- **Forum topics always showing same messages** — The auto-refresh (every 3s) was fetching messages without the `topic_id` filter, immediately replacing topic-specific messages with all chat messages. Now properly passes `topic_id` during refresh.
- **"Deleted Account" shown as group name in forum chats** — Clicking a topic passed a minimal object (only `id` and `is_forum`) to the message view, causing `getChatName()` to fall through to "Deleted Account". Now stores and passes the full chat object with title/name fields.

## [6.2.11] - 2026-02-08

### Fixed

- **Backup summary showing zero stats** — The backup completion summary (`Total chats: 0`, `Total messages: 0`, etc.) now calculates statistics directly instead of reading cached values from the viewer. This also pre-populates the stats cache for the viewer on first startup.

### Security

- **Redacted database URL in logs** — The `_safe_url()` method now reconstructs the logged URL entirely from non-sensitive environment variables, ensuring no credential leakage even when `DATABASE_URL` contains a password (CodeQL `py/clear-text-logging-sensitive-data`).

## [6.2.10] - 2026-02-07

### Changed

- **`SECURE_COOKIES` auto-detection** — Default changed from `true` to auto-detect. The viewer now inspects the `X-Forwarded-Proto` header and request scheme to set the `Secure` cookie flag automatically. Behind HTTPS reverse proxies it is `Secure`; over plain HTTP it is not. Explicit `true`/`false` override still works. This fixes silent login failures for users accessing the viewer over HTTP without setting the env var.

### Fixed

- **Archived chats visible in restricted viewers** — The `/api/archived/count` endpoint now respects `DISPLAY_CHAT_IDS`, so the "Archived Chats" row only appears if there are actually archived chats visible to the viewer instance.
- **Doubled archived chats on first click** — Fixed an infinite scroll race condition where navigating to the archived view could trigger a concurrent append fetch (stale `hasMoreChats` from the previous view), duplicating all chat entries on first visit.

## [6.2.9] - 2026-02-07

### Fixed

- **Viewer blank blue page** — Vue.js 3 in-browser template compiler requires `'unsafe-eval'` in the CSP `script-src` directive (it uses `new Function()` internally). Without it, Vue loads but silently fails to compile templates, leaving a blank page. Added `'unsafe-eval'` to fix rendering. Bug present since v6.2.3.

## [6.2.8] - 2026-02-07

### Fixed

- **Viewer CSS/JS broken since v6.2.3** — Content-Security-Policy header blocked all CDN resources (Tailwind CSS, Vue.js, Google Fonts, FontAwesome, Flatpickr), causing the viewer to render without styling or interactivity. Added required CDN domains to `script-src`, `style-src`, and `font-src` directives.

## [6.2.7] - 2026-02-07

### Changed

- **Python 3.14 base image** — Bumped Docker base from `python:3.11-slim` to `python:3.14-slim` in both `Dockerfile` and `Dockerfile.viewer`. All dependencies have pre-built cp314 wheels.
- **Python 3.14 type annotations** — Removed string quotes from forward references (PEP 649 deferred evaluation), replaced `Optional[X]` with `X | None`, simplified `AsyncGenerator` type args (PEP 585).
- **PEP 758 except formatting** — Unparenthesized except clauses now used where applicable.
- **CI updated to Python 3.14** — Tests and lint workflows now run on Python 3.14.
- **Dependabot dev image builds skipped** — `docker-publish-dev` workflow no longer fails on Dependabot PRs (they lack Docker Hub secrets).

## [6.2.6] - 2026-02-07

### Fixed

- **SQLite viewer crash** — Viewer container failed to start when using SQLite because `PRAGMA journal_mode=WAL` requires write access to create `.db-wal` and `.db-shm` sidecar files. WAL and `create_all` are now wrapped in try/except so the viewer degrades gracefully to default journal mode instead of crashing. (#61)
- **Read-only volume mount** — Removed `:ro` from the viewer volume in `docker-compose.yml` since SQLite WAL needs write access. Added comment explaining when `:ro` is safe (PostgreSQL only).

## [6.2.5] - 2026-02-07

### Fixed

- **CodeQL security alerts resolved** — Replaced weak SHA256 auth token with PBKDF2-SHA256 (600k iterations), fixed stack trace exposure in `/internal/push`, and eliminated clear-text password logging by constructing log-safe strings from non-sensitive env vars.
- **CORS credentials with wildcard origins** — Disabled `allow_credentials` when `CORS_ORIGINS=*` (browser security requirement).
- **Auth cookie `Secure` flag** — Cookie now sets `Secure=true` by default, configurable via `SECURE_COOKIES` env var.
- **`/internal/push` access control** — Endpoint restricted to private IPs only (loopback + RFC 1918).
- **Dependabot config** — Removed invalid duplicate Docker ecosystem entry.

### Changed

- **Roadmap updated** — Reflects current v6.x implementation, reordered milestones, added new feature ideas.

## [6.2.4] - 2026-02-07

### Changed

- **Unified environment variables reference** — Consolidated 8+ scattered subsections into one comprehensive table with Scope column (B=backup, V=viewer, B/V=both) and bold category separators.
- **Documented missing env vars** — Added `CORS_ORIGINS`, `SECURE_COOKIES`, and `MASS_OPERATION_BUFFER_DELAY` to the reference table.
- **`ENABLE_LISTENER` master switch** — Prominently documented that `ENABLE_LISTENER=false` disables all `LISTEN_*` and `MASS_OPERATION_*` variables.
- **docker-compose.yml** — Added all missing env vars to both backup and viewer services (listener sub-settings, mass operation, CORS, secure cookies, notifications).
- **.env.example** — Complete rewrite with all variables organized into clear sections.

## [6.2.3] - 2026-02-07

### Added

- **Dependabot configuration** — Automated dependency updates for pip (weekly), GitHub Actions (monthly), and Docker base images (weekly). Groups minor/patch updates, ignores major bumps.
- **Ruff linter and formatter** — Configured in `pyproject.toml` with CI workflow. Replaces flake8/black/isort with a single fast tool. Entire codebase auto-formatted.
- **Pre-commit hooks** — `.pre-commit-config.yaml` with Ruff + standard hooks (check-yaml, trailing-whitespace, etc.).
- **CodeQL security scanning** — Weekly SAST analysis plus on every PR.
- **SECURITY.md** — Responsible disclosure policy with supported versions and scope.
- **CONTRIBUTING.md** — Developer setup guide, branch naming, commit conventions, and testing instructions.
- **PR template** — Checklists for type of change, database changes, data consistency, testing, and security.
- **CODEOWNERS** — Routes all PR reviews to @GeiserX.
- **`.editorconfig`** — Consistent formatting across editors (UTF-8, LF, Python 4-space, YAML 2-space).
- **Content-Security-Policy headers** — CSP, X-Frame-Options, X-Content-Type-Options, and Referrer-Policy on all responses.
- **`CORS_ORIGINS` environment variable** — Configure allowed CORS origins (default: `*` without credentials).
- **`SECURE_COOKIES` environment variable** — Control `secure` flag on auth cookie (default: `true`; set `false` for local HTTP development).

### Fixed

- **CORS misconfiguration** — Removed `allow_credentials=True` when using wildcard origins (browser security requirement). Restricted allowed methods to GET/POST.
- **`/internal/push` access control** — Endpoint now enforces private IP allowlist (loopback + RFC 1918 ranges) instead of silently allowing all requests.
- **Auth cookie missing `secure` flag** — Cookie now sets `secure=True` by default, preventing transmission over plain HTTP.

### Changed

- **Docker Compose security hardening** — Both services now use `read_only: true`, `cap_drop: [ALL]`, `security_opt: [no-new-privileges:true]`, and `tmpfs: [/tmp]`. Viewer volume mounted read-only.
- **GitHub Actions bumped** — `docker/build-push-action` v5→v6, `codecov/codecov-action` v4→v5.
- **Removed `.cursor/rules/project.mdc`** — Redundant with `CLAUDE.md` which is the single source of truth for AI assistant configuration.

## [6.2.2] - 2026-02-07

### Fixed

- **Migration 006 stamping for `create_all()` databases** — SQLite databases created by `create_all()` already include all v6.2.0 schema (forum_topics, is_forum, etc.) but had no `alembic_version`. The stamping logic only detected up to 005, so on restart it tried to re-run migration 006 and failed with `duplicate column name: is_forum`. Now detects the `forum_topics` table as a marker for migration 006

## [6.2.1] - 2026-02-07

### Fixed

- **SQLite migration error on upgrade** — Existing SQLite databases created before Alembic was introduced had no `alembic_version` table. On upgrade to v6.2.0, the entrypoint ran all migrations from scratch, causing `table chats already exists` error. Now detects pre-Alembic SQLite databases and stamps the correct migration version before upgrading (#61)
- **PostgreSQL stamping improvement** — Added migration 005 detection to the PostgreSQL stamping logic (previously only detected up to 004)

## [6.2.0] - 2026-02-06

### Added

- **Forum topics** — Detect forum-enabled channels and extract topic threading (`reply_to_top_id`). Fetch topic metadata via `GetForumTopicsRequest` with fallback inference. Resolve custom emoji document IDs to real unicode emojis. Viewer shows topic list with emoji icons, color indicators, and per-topic message drill-down
- **Chat folders** — Sync user-created Telegram folders via `GetDialogFiltersRequest`. Folder tab bar in viewer sidebar with dynamic filtering
- **Archived chats** — Fetch archived dialogs via `get_dialogs(folder=1)` with clean separation from regular dialogs. Apply same INCLUDE/EXCLUDE/CHAT_TYPES filters. Archived section in viewer with count badge
- **Viewer navigation** — Navigation stack for smart back-button across all views, Telegram-like back navigation preserving main panel content
- **API additions** — `GET /api/folders`, `GET /api/chats/{id}/topics`, `GET /api/archived/count`, plus `archived`, `folder_id`, `topic_id` query params on existing endpoints

### Fixed

- **iOS/mobile scroll** — Fix scroll not working until a programmatic scroll activated it

### Changed

- **Database stability** — PostgreSQL advisory lock to prevent migration deadlocks with concurrent containers. Skip `create_all()` for PostgreSQL (Alembic manages schema exclusively)
- **Migration 006** — Adds `is_forum`, `is_archived` columns to `chats`; `reply_to_top_id` column to `messages`; new tables: `forum_topics`, `chat_folders`, `chat_folder_members`

## [6.1.1] - 2026-02-06

### Fixed

- **Critical: `schedule` command would silently do nothing** - The `run_schedule` function in the CLI called the async `scheduler.main()` without `asyncio.run()`, causing the scheduler to never actually start. This affected all Docker deployments using `python -m src schedule`.

### Changed

- **Removed `:latest` tag from CLI help text** - Docker examples in `--help` output now use `<version>` placeholder instead of `:latest`, following the project convention of always using specific version tags.

## [6.1.0] - 2026-02-06

### Community Contributions

This release includes a major contribution from **[@yarikoptic](https://github.com/yarikoptic)** (Yaroslav Halchenko) - thank you for this substantial improvement to the project!

### Added

- **Unified CLI interface** (`python -m src <command>`) - All operations now route through a single entry point with intuitive subcommands: `auth`, `backup`, `schedule`, `export`, `stats`, `list-chats`. Includes comprehensive `--help` with workflow guidance. (contributed by @yarikoptic, PR #57)

- **Python packaging with `pyproject.toml`** - Proper PEP 621 package definition with centralized dependencies. Install locally with `pip install -e .` to get the `telegram-archive` command. (contributed by @yarikoptic, PR #57)

- **`--data-dir` option for local development** - Override the default `/data` directory to avoid permission issues when developing outside Docker:
  ```bash
  telegram-archive --data-dir ./data list-chats
  python -m src --data-dir ./data backup
  ```

- **`telegram-archive` executable script** - Direct execution without installation (`./telegram-archive --help`). (contributed by @yarikoptic, PR #57)

- **Smart database migrations in entrypoint** - Migrations now skip for `auth` command (no DB needed yet) and check database existence before running SQLite migrations. (contributed by @yarikoptic, PR #57)

### Changed

- **Dockerfile default CMD now shows help** - Running the container without an explicit command displays help instead of silently starting the scheduler. The `docker-compose.yml` explicitly runs `schedule`. This is a behavioral change for users running `docker run` without a command - add `python -m src schedule` to your command.

- **Unified command syntax** - Old module-based commands (`python -m src.telegram_backup`, `python -m src.export_backup stats`) are replaced by `python -m src backup`, `python -m src stats`, etc.

## [6.0.3] - 2026-02-02

### Community Contributions

This release includes contributions from **[@yarikoptic](https://github.com/yarikoptic)** - welcome to the project! 🎉

### Improved

- **Better error messages for permission issues** (#54, #55) - Authentication setup now provides clear troubleshooting guidance when encountering permission errors (common with Podman or Docker UID mismatches):
  ```
  PERMISSION ERROR - Unable to write to session directory

  For Podman users:
    Add --userns=keep-id to your run command

  For Docker users:
    mkdir -p data && sudo chown -R 1000:1000 data
  ```

### Changed

- **Standardized on `docker compose` (v2) syntax** - All documentation and scripts now use the modern `docker compose` command instead of the deprecated `docker-compose` (v1). Docker Compose v2 has been built into Docker CLI since mid-2021, and v1 was deprecated in July 2023. (contributed by @yarikoptic)

- **`init_auth.sh` is now executable by default** - No need to manually run `chmod +x init_auth.sh` before using the script. (contributed by @yarikoptic)

### Added

- **Shellcheck CI workflow** - Added GitHub Actions workflow to lint shell scripts on push/PR, improving code quality for bash scripts. (contributed by @yarikoptic)

## [6.0.2] - 2026-02-02

### Fixed
- **Reduced Telethon disconnect warnings** (#50) - Added graceful disconnect handling to reduce "Task was destroyed but it is pending" asyncio warnings during shutdown or reconnection. These warnings are caused by a [known Telethon issue](https://github.com/LonamiWebs/Telethon/issues/782) and don't affect functionality.

### Technical
- Added small delay after `client.disconnect()` to allow internal task cleanup
- Wrapped disconnect in try/except to handle cleanup errors gracefully

## [6.0.1] - 2026-01-30

### Fixed
- **Graceful handling of inaccessible chats** (fixes #49) - When you lose access to a channel/group (kicked, banned, left, or it went private), the backup now logs a clean warning instead of a full error traceback:
  ```
  WARNING - → Skipped (no access): ChannelPrivateError
  ```
  Previously this would show a confusing multi-line error that looked like a bug.

### Technical
- Added specific error handling for `ChannelPrivateError`, `ChatForbiddenError`, and `UserBannedInChannelError`
- These Telegram API responses are now treated as expected conditions, not application errors

## [6.0.0] - 2026-01-28

### ⚠️ Breaking Changes

This is a major release with breaking schema changes. **Backup your database before upgrading.**

#### Normalized Media Storage

Media metadata is now stored exclusively in the `media` table instead of being duplicated in the `messages` table.

**Removed columns from `messages` table:**
- `media_type`
- `media_id`
- `media_path`

**API response format changed:**

Before (v5.x):
```json
{
  "id": 123,
  "media_type": "photo",
  "media_path": "/data/backups/media/123/file.jpg",
  "media_file_name": "photo.jpg",
  "media_mime_type": "image/jpeg"
}
```

After (v6.0.0):
```json
{
  "id": 123,
  "media": {
    "type": "photo",
    "file_path": "/data/backups/media/123/file.jpg",
    "file_name": "photo.jpg",
    "file_size": 12345,
    "mime_type": "image/jpeg",
    "width": 1920,
    "height": 1080
  }
}
```

#### Service Messages and Polls

- Service messages: Now detected by `raw_data.service_type === 'service'` instead of `media_type === 'service'`
- Polls: Now detected by presence of `raw_data.poll` instead of `media_type === 'poll'`

### Added

#### Simple Whitelist Mode with `CHAT_IDS` (fixes #48)

New `CHAT_IDS` environment variable provides a simple way to backup only specific chats:

```bash
# Backup ONLY these 2 channels - nothing else
CHAT_IDS=-1001234567890,-1009876543210
```

**Two filtering modes:**

| Mode | When | How it works |
|------|------|--------------|
| **Whitelist** | `CHAT_IDS` is set | Backup ONLY the listed chats. All other settings ignored. |
| **Type-based** | `CHAT_IDS` not set | Use `CHAT_TYPES` + `INCLUDE`/`EXCLUDE` filters (existing behavior). |

This solves the common confusion where users expected `CHANNELS_INCLUDE_CHAT_IDS` to act as a whitelist, but it was actually additive.

#### Removed `LISTEN_ALBUMS` Setting (fixes #46)

The `LISTEN_ALBUMS` setting was redundant and has been removed. Albums are now automatically handled via `grouped_id` in the NewMessage handler. The viewer groups messages by `grouped_id` to display albums correctly.

#### Foreign Key Constraints
- `media(message_id, chat_id)` → `messages(id, chat_id)` (ON DELETE CASCADE)
- `reactions.user_id` → `users.id` (nullable, ON DELETE SET NULL)

**Note:** `messages.sender_id` does NOT have a FK constraint because sender_id can contain channel/group IDs that aren't in the users table. The relationship is maintained at ORM level only.

#### New Indexes
- `idx_messages_reply_to` - Fast reply message lookups
- `idx_media_downloaded` - Find undownloaded media by chat
- `idx_media_type` - Filter media by type
- `idx_reactions_user` - User reaction queries
- `idx_chats_username` - Chat username lookups
- `idx_users_username` - User username lookups

### Changed

- **Media file_path column type**: Changed from `String(500)` to `Text` to support longer paths
- **Media relationship**: Messages now have a `media_items` relationship for direct access

### Migration Guide

The Alembic migration handles data migration automatically:

1. **Backup your database** before upgrading
2. The migration will:
   - Copy any missing media data from `messages` to `media` table
   - Create a backup table `_messages_media_backup` for rollback
   - Drop the `media_type`, `media_id`, `media_path` columns
   - Add foreign key constraints
   - Create new indexes

**Run the migration:**
```bash
# If using Docker
docker exec telegram-backup alembic upgrade head

# If running locally
alembic upgrade head
```

**Rollback if needed:**
```bash
alembic downgrade 004
```

### Technical Notes

- SQLite: Uses table recreation for schema changes (SQLite doesn't support DROP COLUMN in older versions)
- PostgreSQL: Uses direct ALTER TABLE operations
- Migration is reversible - downgrade restores columns from backup table

## [5.4.9] - 2026-01-28

### Added

- **Notification deep links** — Clicking a push notification now opens the viewer directly at the relevant chat

## [5.4.8] - 2026-01-27

### Fixed

- **Migration retry logic** — Added retry logic for PostgreSQL connection during migrations, handling transient connection failures on startup

## [5.4.7] - 2026-01-26

### Fixed

- **Push notifications respect `DISPLAY_CHAT_IDS`** — Push notifications now filter by the viewer's `DISPLAY_CHAT_IDS` configuration, preventing notifications for chats not shown in the viewer

## [5.4.6] - 2026-01-26

### Fixed

- **Auto-stamp pre-Alembic databases** — Existing databases created before Alembic was introduced are now automatically detected and stamped with the correct migration version on startup

## [5.4.5] - 2026-01-26

### Fixed

- **PWA icon backgrounds** — Added dark background to PWA icons for better visibility on light home screens

## [5.4.4] - 2026-01-26

### Added

- **PWA manifest and dark logo** — Proper PWA manifest with dark logo for installable web app experience

## [5.4.3] - 2026-01-26

### Fixed

- **VAPID push headers** — Use `py_vapid sign()` for VAPID headers, fixing push notification delivery failures

## [5.4.2] - 2026-01-26

### Fixed

- **Service worker scope** — Serve service worker from root with correct scope, fixing push notification registration failures

## [5.4.1] - 2026-01-25

### Fixed
- **Scroll-to-bottom button not appearing** - Fixed detection logic for `flex-col-reverse` containers where `scrollTop` is negative when scrolled up

## [5.4.0] - 2026-01-25

### Added

#### Multiple Pinned Messages Support
- **Pinned message banner** - Shows currently pinned message at the top of the chat, matching Telegram's UI
- **Pin navigation** - Click the message content to scroll to that pinned message and cycle through others
- **Pin count indicator** - Shows "(1 of N)" when multiple messages are pinned
- **Pinned Messages view** - Click the list icon to view all pinned messages in a dedicated view
- **Real-time pin sync** - Listener now catches pin/unpin events when `ENABLE_LISTENER=true`
- **Automatic pin sync** - Pinned messages are synced on every backup (no manual migration needed)
- **API endpoint** - `GET /api/chats/{chat_id}/pinned` returns all pinned messages

#### Database
- **`is_pinned` column** - New column on messages table to track pinned status
- **Alembic migration** - Migration `004` adds the column and index automatically

### Fixed
- **Auto-load older messages** - Replaced manual "Load older messages" button with automatic Intersection Observer loading
- **Telegram-style loading spinner** - Shows spinning indicator while fetching older messages
- **Alembic migrations auto-run** - Docker image now includes Alembic and runs migrations automatically on startup for PostgreSQL

### Upgrade Notes

**Database Migration Required:**

The migration runs automatically on startup. If you're using PostgreSQL, ensure the backup container has write access.

After upgrading, pinned messages will be populated on the next backup run. If you want to populate them immediately without waiting for the next backup:

```bash
# Trigger a manual backup to sync pinned messages
docker exec telegram-backup python -m src backup
```

If using the real-time listener (`ENABLE_LISTENER=true`), pin/unpin events will be captured automatically going forward.

## [5.3.7] - 2026-01-22

### Fixed
- **Avatar filename mismatch** (#35, #41) - Avatars are now saved as `{chat_id}_{photo_id}.jpg` to match what the viewer expects. Previously saved as `{chat_id}.jpg` which caused avatars to not display.

### Added
- **`scripts/cleanup_legacy_avatars.py`** - Utility script to remove old `{chat_id}.jpg` avatar files after they've been replaced by the new format. Run with `--dry-run` to preview changes.

### Changed
- **Shared avatar utility** - Avatar path generation moved to `src/avatar_utils.py` for consistency between backup and listener
- **Skip redundant downloads** - Avatars are only downloaded when the file doesn't exist or is empty

### Upgrade Notes
Legacy avatar files (`{chat_id}.jpg`) are still supported via fallback. To clean up old files after new-format avatars are downloaded:
```bash
docker exec telegram-backup python scripts/cleanup_legacy_avatars.py --dry-run  # Preview
docker exec telegram-backup python scripts/cleanup_legacy_avatars.py            # Apply
```

## [5.3.6] - 2026-01-21

### Fixed

- **Avatar download type check** — Avatar download now uses photo type check instead of `photo_id`, fixing cases where avatars failed to download

## [5.3.5] - 2026-01-21

### Fixed

- **Avatar download on `photo_changed` event** — Avatars are now downloaded when a `photo_changed` chat action event is detected by the listener

## [5.3.4] - 2026-01-21

### Fixed

- **Push notification session factory** — Corrected session factory access in push notifications, fixing notification delivery failures

## [5.3.3] - 2026-01-20

### Fixed
- **Listener media deduplication** - Real-time listener now uses the same deduplication logic as scheduled backups, creating symlinks to `_shared` directory instead of downloading duplicates

## [5.3.2] - 2026-01-20

### Added
- **Forwarded message info** - Shows the original sender's name for forwarded messages (resolved from Telegram when possible)
- **Channel post author** - Shows the post author (signature) for channel messages when enabled in the channel

### Fixed
- **Avatar refresh not working** (#35) - Simplified avatar logic to always update on each backup. Removed `AVATAR_REFRESH_HOURS` config (was unreliable)

### Removed
- `AVATAR_REFRESH_HOURS` environment variable - Avatars now update on every backup run automatically

## [5.3.1] - 2026-01-20

### Fixed
- **Album duplicates showing** - Fixed `grouped_id` comparison (string vs integer) causing albums to show duplicate placeholder messages. Added `getGroupedId()` helper that converts to string for consistent comparison.

### Added
- **Service messages** - Chat actions (photo changed, title changed, user joined/left) now display as centered service messages in the viewer, like the real Telegram client
- **`scripts/normalize_grouped_ids.py`** - Migration script to normalize old `grouped_id` values to strings. Run with `--dry-run` to preview changes.

### Upgrade Notes
If you have existing albums showing as duplicates, run the migration script:
```bash
docker exec telegram-backup python scripts/normalize_grouped_ids.py --dry-run  # Preview
docker exec telegram-backup python scripts/normalize_grouped_ids.py            # Apply
```

## [5.3.0] - 2026-01-19

### Fixed

#### Bug Fixes
- **Long message notification error** (#36) - Truncate notification payload to avoid PostgreSQL NOTIFY 8KB limit
- **Non-Latin export encoding** (#34) - JSON export now uses UTF-8 encoding with RFC 5987 filename encoding
- **ChatAction photo_removed error** (#28) - Fixed `AttributeError: 'Event' object has no attribute 'photo_removed'`
- **Album grouping flaky** (#29) - Albums now save correct media_type (photo/video) instead of generic 'album'
- **Album media not downloading** (#31) - Album handler now downloads media when `LISTEN_NEW_MESSAGES_MEDIA=true`
- **Sender name position** - Fixed sender names appearing at bottom instead of top with flex-col-reverse layout

### Changed
- Improved documentation for chat filtering options (`GLOBAL_INCLUDE_CHAT_IDS` vs type-specific) (#33)

## [5.2.0] - 2026-01-18

### Fixed

#### Critical Bug Fixes
- **`get_statistics` missing** - Fixed `AttributeError: 'DatabaseAdapter' object has no attribute 'get_statistics'` at end of backup (#23)
- **FK violation on new chats** - Listener now creates chat record before inserting messages, fixing foreign key violations when adding new `PRIORITY_CHAT_IDS` (#25)
- **VIEWER_TIMEZONE not applied** - Times were showing in UTC instead of configured timezone; now properly converts from UTC to viewer timezone (#24)
- **LOG_LEVEL=WARN not working** - Added alias mapping from `WARN` to `WARNING` for Python compatibility (#26)
- **Date separators position** - Fixed date separators appearing at wrong position with flex-col-reverse layout

#### Mobile UI Improvements (iOS/Android)
- **Avatar distortion** - Chat avatars were rendering as ellipsoids on mobile; now perfectly round with `aspect-square` and `shrink-0`
- **Chat name overflow** - Long channel names caused massive header bars; now truncated with `max-width` on mobile
- **Search bar too wide** - Reduced from fixed 256px to responsive `w-28 sm:w-48 md:w-64`
- **Export button hidden** - Was pushed off-screen on small devices; now always visible with compact sizing
- **White status bar strips** - Added `theme-color` meta tag and safe area insets for proper iOS status bar theming

### Added

#### Integrated Media Lightbox
- **Image lightbox** - Click images to view fullscreen instead of opening new tab
- **Video lightbox** - Videos now open in integrated player with autoplay
- **Media navigation** - Navigate between all media (photos, videos, GIFs) with arrow keys or buttons
- **Keyboard shortcuts** - `←`/`→` to navigate, `Esc` to close
- **Play button overlay** - Video thumbnails show play button for clear affordance
- **Download button** - Download media directly from lightbox

#### Performance & UX
- **flex-col-reverse scroll** - Messages container uses CSS-based instant scroll-to-bottom (no JS hacks, better mobile performance)
- iOS Safe Area support (`env(safe-area-inset-*)`) for notch/Dynamic Island devices
- `apple-mobile-web-app-capable` meta tag for PWA-like experience
- Responsive header padding (`px-2 py-2` on mobile, `px-4 py-3` on desktop)

## [5.1.0] - 2026-01-18

### Fixed

#### iOS Safari / In-App Browser Compatibility
- **Critical**: Fixed JavaScript crash when `Notification` API is undefined (iOS Safari, in-app browsers)
  - The Vue app would crash before auth check could run, showing "Authentication is disabled"
  - Now uses `typeof Notification !== 'undefined'` check instead of optional chaining
- **Fixed**: Auth check returning `null` instead of `false` when cookie is missing
  - Python's `None and X` returns `None`, not `False` - now wrapped in `bool()`
- Added `authCheckFailed` state with helpful message for in-app browser users

#### Notification Improvements
- Added "Notifications blocked" banner when push is subscribed but browser has denied permission
- Users can unsubscribe from push directly from the banner

### Added
- **`AUTH_SESSION_DAYS`** - Configure authentication session duration (default: 30 days)
- Auth test page at `/static/test-auth.html` for debugging (temporary)

### Documentation
- Added missing env vars: `AUTH_SESSION_DAYS`, `BATCH_SIZE`, `DATABASE_TIMEOUT`, `SESSION_NAME`
- Updated mass operation protection docs to reflect actual behavior (rate limiting, not zero-footprint)

## [5.0.0] - 2026-01-18

### ⚠️ Major Release - Real-time Sync & Media Path Changes

This release introduces **real-time message sync**, **zero-footprint mass operation protection**, and **consistent media path naming**. Migration scripts are provided for existing installations.

### Added

#### Real-time Listener Mode
- **`ENABLE_LISTENER`** - Background listener for instant sync (no waiting for scheduled backup)
- **`LISTEN_EDITS`** - Apply text edits to backed up messages in real-time
- **`LISTEN_DELETIONS`** - Mirror deletions from Telegram (with protection, see below)
- **`LISTEN_NEW_MESSAGES`** - Save new messages immediately (default: true)
- **`LISTEN_NEW_MESSAGES_MEDIA`** - Download media in real-time (default: false)
- **`LISTEN_CHAT_ACTIONS`** - Track chat photo/title changes, member joins/leaves
- **`LISTEN_ALBUMS`** - Detect and group album uploads together

#### Mass Operation Rate Limiting
- **Sliding-window rate limiter** protects against mass edit/deletion attacks
- **`MASS_OPERATION_THRESHOLD`** - Max operations per chat before blocking (default: 10)
- **`MASS_OPERATION_WINDOW_SECONDS`** - Time window for counting operations (default: 30)
- First N operations are applied, then chat is blocked for remainder of window
- To prevent ANY deletions from affecting your backup, set `LISTEN_DELETIONS=false`

#### Priority Chats
- **`PRIORITY_CHAT_IDS`** - Process these chats FIRST in all backup/sync operations
- Useful for ensuring important chats are always backed up before others

#### Viewer Enhancements
- **WebSocket real-time updates** - New messages appear instantly without refresh
- **Infinite scroll** - Cursor/keyset pagination for large chats
- **Album grid display** - Photo/video albums shown as grids like Telegram
- **Compact stats dropdown** - Stats moved to dropdown next to header
- **Per-chat stats** - Message count, media count, total size per chat
- **"Real-time sync" indicator** - Shows when listener is active
- **`SHOW_STATS`** - Hide stats dropdown for restricted viewers (default: true)

#### Web Push Notifications
- **`PUSH_NOTIFICATIONS`** - Notification mode: `off`, `basic`, `full` (default: basic)
  - `off` - No notifications at all
  - `basic` - In-browser notifications (tab must be open)
  - `full` - **Persistent Web Push** (works even when browser is closed!)
- **Auto-generated VAPID keys** - Stored in database, persist across restarts
- **Subscription management** - Subscriptions survive container restarts and updates
- **Automatic cleanup** - Expired subscriptions removed automatically
- **Optional custom VAPID keys** via `VAPID_PRIVATE_KEY`, `VAPID_PUBLIC_KEY`, `VAPID_CONTACT`

#### Migration Scripts
- **`scripts/migrate_media_paths.py`** - ⚠️ **REQUIRED** - Normalizes media folder names to use marked IDs
- **`scripts/update_media_sizes.py`** - ⚠️ **REQUIRED** - Populates file_size for accurate stats
- **`scripts/detect_albums.py`** - ⚠️ **HIGHLY RECOMMENDED** - Detect albums in existing backups for album grid display
- **`scripts/deduplicate_media.py`** - ⚠️ **HIGHLY RECOMMENDED** - Global deduplication using symlinks (saves disk space)
- **`scripts/restore_chat.py`** - Repost archived messages to Telegram

### Changed
- **Shared Telethon client** - Backup and listener share connection (avoids session DB locks)
- **WAL mode for session DB** - Better concurrency for Telethon session
- **Media folder naming** - Groups/channels now use marked IDs (e.g., `-35258041/` not `35258041/`)
- **Bulk SQL operations** - Migration scripts use single queries per batch (10-100x faster)

### Fixed
- Media 404s due to inconsistent folder naming (positive vs negative IDs)
- Audio files served with wrong Content-Type (now audio/ogg, audio/mp3, etc.)
- Stats calculation error with Decimal types (JSON serialization)
- Session DB locking when running backup and listener simultaneously

### ⚠️ Migration Required

**If upgrading from v4.x with existing data:**

1. **Run migration scripts** (inside Docker container):
   ```bash
   # 1. Normalize media paths (REQUIRED)
   docker run --rm -e DB_TYPE=postgresql ... python -m scripts.migrate_media_paths

   # 2. Update file sizes for accurate stats (REQUIRED)
   docker run --rm -e DB_TYPE=postgresql ... python -m scripts.update_media_sizes

   # 3. Detect albums for grid display (HIGHLY RECOMMENDED)
   docker run --rm -e DB_TYPE=postgresql ... python -m scripts.detect_albums

   # 4. Deduplicate media files (HIGHLY RECOMMENDED)
   docker run --rm -e DB_TYPE=postgresql ... python -m scripts.deduplicate_media
   ```

2. **Update docker-compose.yml** with new env variables (see README)

See [Upgrading to v5.0.0](#upgrading-to-v500-from-v4x) below for detailed instructions.

### Related Issues
- Fixes #12 - Timezone-aware datetime sorting
- Fixes #20 - Real-time sync for edits/deletions
- Fixes #21 - Mass operation protection
- Fixes #22 - Media path consistency

## [4.1.5] - 2026-01-15

### Improved
- **Quick Start guide** - Expanded with step-by-step instructions for beginners
- **Database configuration** - Added prominent warning about viewer needing same DB path
- **Troubleshooting table** - Common permission and setup issues
- **docker-compose.yml** - Clearer comments about matching DB settings

### Added
- `scripts/release.sh` - Validates changelog entry before allowing tag creation

## [4.1.4] - 2026-01-15

### Changed
- Moved all upgrade notices from README to `docs/CHANGELOG.md`
- README now references CHANGELOG for upgrade instructions

### Improved
- Release workflow now extracts changelog notes for GitHub releases
- Added release guidelines to CLAUDE.md
- Documented chat ID format requirements

## [4.1.3] - 2026-01-15

### Added
- Prominent startup banner showing SYNC_DELETIONS_EDITS status
- Makes it clear why backup re-checks all messages from the start

## [4.1.2] - 2026-01-15

### Fixed
- **PostgreSQL reactions sequence out of sync** - Auto-detect and recover from sequence drift
- Prevents `UniqueViolationError` on reactions table after database restores

### Added
- `scripts/fix_reactions_sequence.sql` - Manual fix script for affected users
- Troubleshooting section in README for this issue

## [4.1.1] - 2026-01-15

### Added
- **Auto-correct DISPLAY_CHAT_IDS** - Viewer automatically corrects positive IDs to marked format (-100...)
- Helps users who forget the -100 prefix for channels/supergroups

## [4.1.0] - 2026-01-14

### Added
- **Real-time listener** for message edits and deletions (`ENABLE_LISTENER=true`)
- Catches changes between scheduled backups
- `SYNC_DELETIONS_EDITS` option for batch sync of all messages

### Fixed
- Timezone handling for `edit_date` field (PostgreSQL compatibility)
- Tests updated for pytest compatibility

## [4.0.7] - 2026-01-14

### Fixed
- Strip timezone from `edit_date` before database insert/update
- Prevents `asyncpg.DataError` with PostgreSQL TIMESTAMP columns

## [4.0.6] - 2026-01-14

### Fixed
- **CRITICAL: Chat ID format mismatch** - Use marked IDs consistently
- Chats now stored with proper format (-100... for channels/supergroups)

### ⚠️ Breaking Change
**Database migration required if upgrading from v4.0.5!**

See [Upgrading to v4.0.6](#upgrading-to-v406-from-v405) below.

## [4.0.5] - 2026-01-13

### Added
- CI workflow for dev builds on PRs
- Tests for timezone and ID format handling

### Known Issues
- Chat ID format bug (fixed in v4.0.6)

## [4.0.4] - 2026-01-12

### Fixed
- `CHAT_TYPES=` (empty string) now works for whitelist-only mode
- Previously caused ValueError due to incorrect env parsing

## [4.0.3] - 2026-01-11

### Fixed
- Environment variable parsing for empty CHAT_TYPES

## [4.0.2] - 2026-01-05

### Changed

- **Viewer title** — Renamed viewer browser title to "Telegram Archive"
- **PostgreSQL version** — Updated docker-compose example to PostgreSQL 18

## [4.0.1] - 2026-01-05

### Fixed

- **Timezone stripping for PostgreSQL** — Strip timezone from datetimes for PostgreSQL compatibility
- **Async merge fix** — Fixed async database merge operations

### Added

- **Migration script** — Added migration script for v3.x to v4.0 database upgrade
- **Upgrade guide** — Added v3.x to v4.0 upgrade documentation and updated docker-compose.yml with new image names

## [4.0.0] - 2026-01-10

### ⚠️ Breaking Change
**Docker image names changed!**

| Old (v3.x) | New (v4.0+) |
|------------|-------------|
| `drumsergio/telegram-backup-automation` | `drumsergio/telegram-archive` |
| Same image with command override | `drumsergio/telegram-archive-viewer` |

See [Upgrading from v3.x to v4.0](#upgrading-from-v3x-to-v40) below.

### Changed
- Split into two Docker images (backup + viewer)
- Viewer image is smaller (~150MB vs ~300MB)

## [3.0.5] - 2025-12-31

### Fixed

- **Empty `CHAT_TYPES` for whitelist-only mode** — Allow empty `CHAT_TYPES` for users who only want to back up explicitly listed chats

### Added

- **GitHub issue templates** — Bug report, feature request, and question templates
- **FUNDING.yml** — GitHub Sponsors configuration
- **Roadmap** — Added roadmap section with planned features including multi-tenancy, OAuth, and magic links

## [3.0.4] - 2025-12-19

### Changed

- **Documentation update** — Updated README and `.env.example` with v2 backward compatibility information

## [3.0.3] - 2025-12-19

### Fixed

- **v2 backward compatibility** — Added backward compatibility for v2 `DATABASE_PATH` and `DATABASE_DIR` environment variables, so upgrades from v2 work without changing configuration

## [3.0.2] - 2025-12-19

### Fixed

- **`create_all` idempotency** — Use `checkfirst=True` in `create_all()` to skip existing tables, preventing errors when restarting with an existing database

## [3.0.1] - 2025-12-19

### Fixed

- **Reaction model foreign key** — Added `ForeignKeyConstraint` to Reaction model for composite key, fixing database integrity issues with reaction storage

## [3.0.0] - 2025-12-19

### Added
- PostgreSQL support
- Async database operations with SQLAlchemy
- Alembic migrations

### Changed
- Database layer rewritten for async

## [2.x] - 2025-XX-XX

### Features
- SQLite database
- Web viewer
- Media download support

---

# Upgrading

## Upgrading to v5.0.0 (from v4.x)

> ⚠️ **Migration Scripts Recommended**

v5.0.0 changes media folder naming to use marked IDs consistently. While the backup will work without migration, **running the migration scripts is highly recommended** for:
- Correct media display in viewer (no 404s)
- Accurate file size statistics
- Album grid display for existing photos/videos

### Migration Steps

1. **Stop your backup container:**
   ```bash
   docker compose stop telegram-backup
   ```

2. **Pull the new image:**
   ```bash
   docker compose pull
   ```

3. **Run migration scripts** (one at a time, wait for each to finish):

   ```bash
   # Replace with your actual values
   NETWORK=telegram-backup_default
   DB_HOST=your-postgres-container
   DB_PASS=your-password
   BACKUP_PATH=/path/to/backups

   # 1. Media path migration (HIGHLY RECOMMENDED)
   docker run --rm \
     -e DB_TYPE=postgresql \
     -e POSTGRES_HOST=$DB_HOST \
     -e POSTGRES_PASSWORD=$DB_PASS \
     -e POSTGRES_USER=telegram \
     -e POSTGRES_DB=telegram_backup \
     -e BACKUP_PATH=/data/backups \
     --network $NETWORK \
     -v $BACKUP_PATH:/data/backups \
     drumsergio/telegram-archive:latest \
     python -m scripts.migrate_media_paths

   # 2. Update file sizes (HIGHLY RECOMMENDED)
   docker run --rm \
     -e DB_TYPE=postgresql \
     -e POSTGRES_HOST=$DB_HOST \
     -e POSTGRES_PASSWORD=$DB_PASS \
     -e POSTGRES_USER=telegram \
     -e POSTGRES_DB=telegram_backup \
     -e BACKUP_PATH=/data/backups \
     --network $NETWORK \
     -v $BACKUP_PATH:/data/backups \
     drumsergio/telegram-archive:latest \
     python -m scripts.update_media_sizes

   # 3. Detect albums (optional but recommended)
   docker run --rm \
     -e DB_TYPE=postgresql \
     -e POSTGRES_HOST=$DB_HOST \
     -e POSTGRES_PASSWORD=$DB_PASS \
     -e POSTGRES_USER=telegram \
     -e POSTGRES_DB=telegram_backup \
     -e BACKUP_PATH=/data/backups \
     --network $NETWORK \
     -v $BACKUP_PATH:/data/backups \
     drumsergio/telegram-archive:latest \
     python -m scripts.detect_albums
   ```

4. **Update docker-compose.yml** with new env variables:
   ```yaml
   environment:
     # ... existing vars ...
     # Real-time listener (recommended)
     ENABLE_LISTENER: true
     LISTEN_EDITS: true
     LISTEN_DELETIONS: true  # ⚠️ Will delete from backup!
     LISTEN_NEW_MESSAGES: true
     # Mass operation protection
     MASS_OPERATION_THRESHOLD: 10
     MASS_OPERATION_WINDOW_SECONDS: 30
     # Optional: Priority chats (processed first)
     # PRIORITY_CHAT_IDS: -1002240913478,-1001234567890
   ```

5. **Start the new version:**
   ```bash
   docker compose up -d
   ```

**If starting fresh:** No migration needed, just use the new image.

---

## Upgrading to v4.0.6 (from v4.0.5)

> 🚨 **Database Migration Required**

v4.0.5 had a bug where chats were stored with positive IDs while messages used negative (marked) IDs, causing foreign key violations.

### Migration Steps

1. **Stop your backup container:**
   ```bash
   docker compose stop telegram-backup
   ```

2. **Run the migration script:**

   **PostgreSQL:**
   ```bash
   curl -O https://raw.githubusercontent.com/GeiserX/Telegram-Archive/master/scripts/migrate_to_marked_ids.sql
   docker exec -i <postgres-container> psql -U telegram -d telegram_backup < migrate_to_marked_ids.sql
   ```

   **SQLite:**
   ```bash
   curl -O https://raw.githubusercontent.com/GeiserX/Telegram-Archive/master/scripts/migrate_to_marked_ids_sqlite.sql
   sqlite3 /path/to/telegram_backup.db < migrate_to_marked_ids_sqlite.sql
   ```

3. **Pull and restart:**
   ```bash
   docker compose pull
   docker compose up -d
   ```

**If upgrading from v4.0.4 or earlier:** No migration needed.
**If starting fresh:** No migration needed.

---

## Upgrading from v3.x to v4.0

> ⚠️ **Docker image names changed**

### Update your docker-compose.yml:

```yaml
# Before (v3.x)
telegram-backup:
  image: drumsergio/telegram-backup-automation:latest

telegram-viewer:
  image: drumsergio/telegram-backup-automation:latest
  command: uvicorn src.web.main:app --host 0.0.0.0 --port 8000

# After (v4.0+)
telegram-backup:
  image: drumsergio/telegram-archive:latest

telegram-viewer:
  image: drumsergio/telegram-archive-viewer:latest
  # No command needed
```

Then:
```bash
docker compose pull
docker compose up -d
```

**Your data is safe** - no database migration needed.

---

## Upgrading from v2.x to v3.0

Transparent upgrade - just pull and restart:
```bash
docker compose pull
docker compose up -d
```

Your existing SQLite data works automatically. v3 detects v2 environment variables for backward compatibility.

**Optional:** Migrate to PostgreSQL - see README for instructions.

---

## Chat ID Format (Important!)

Since v4.0.6, all chat IDs use Telegram's "marked" format:

| Entity Type | Format | Example |
|-------------|--------|---------|
| Users | Positive | `123456789` |
| Basic groups | Negative | `-123456789` |
| Supergroups/Channels | -100 prefix | `-1001234567890` |

**Finding Chat IDs:** Forward a message to @userinfobot on Telegram.

When configuring `GLOBAL_EXCLUDE_CHAT_IDS`, `DISPLAY_CHAT_IDS`, etc., use the marked format.
