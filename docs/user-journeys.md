# User journeys

This page records how people meet Archive-TG and how far they get. Each test-as-user run reads it and updates it.

## Last run

| | |
| --- | --- |
| Date | 2026-12-21 |
| Build walked | Archive-TG 10.0 at commit `09c39599` (branch `rust/v10-switch`) |
| Compared with | 9.15.1 (tag `v9.15.1`), on a copy of the same archive |
| Mode | `--no-fix`: findings were verified and filed, nothing was fixed |
| Walks | 12 planned walks, 1 probe walk, sweeps over the API, access, search, media and other states |
| Security | 0 security findings reported privately |

Every walk ran each journey first on 9.15.1 and then on 10.0, on copies of the same archive. The 10.0 copy also had a few newer messages (see [Dropped by the verifier](#dropped-by-the-verifier)). The archive holds three accounts. No journey opened the third account's chats.

**Read this first.** The context check found product memory in every walker's context. So no journey could score better than "done with help", even when the walker reached the done condition cleanly. The outcomes below compare the two versions fairly. They do not show how a person with no memory of the product would do.

## Surfaces

| Surface | How a person meets it | Walked or swept in this run |
| --- | --- | --- |
| Web viewer, desktop width | Opens the viewer address in a browser | Walks w01, w03, w04, w05, w06 |
| Web viewer, phone width | The same address on a phone-sized screen | Walk w02 |
| Admin settings | Main menu, Admin settings: viewers, share links, activity, sessions | Walks w04, w06 |
| Share links | A link with `#token=` that signs in to one chat | Walk w04, sweep s02 |
| Chat export | More actions, Export chat: JSON or HTML in a ZIP; `archive-tg export-chat` | Walk w03, sweeps |
| HTTP API | `/api/...` routes with a session cookie, `/openapi.json`, `/docs` | Walks w07, w08, sweep s01 |
| Command line | `archive-tg` and `telegram-archive`, from the images or the PyPI wheel | Walk w12, sweeps |
| Settings check | `archive-tg config check / show / migrate / docs` | Walk w12, sweeps |
| Containers and install | `telegram-archive` and `telegram-archive-viewer` images, README Quick start demo | Walk w09 |
| Upgrade from 9.x | The upgrade page, the 9.x login import | Walk w10 |
| Rollback to 9.x | `rollback-viewer.sh` and `prepare_viewer_rollback.py` | Walk w11, sweeps |
| Documentation site | The docs site linked from the README | Walks w08 to w12 |
| Single sign-on (OpenID Connect) | "Sign in with single sign-on" on the login page | Sweeps with a mock provider only |
| Web Push, transcription, webhook | Notifications menu, transcribe button, event webhook | Error paths and mock endpoints only |
| Windows | The x86-64 wheel | Sweeps only |
| Unraid templates, iPhone and Android apps | Community Applications, app stores | Not reached |

Surface inventory notes. These came from reading the docs and the README. They were not walked or verified, and none was filed at the time. They describe the docs on the day of the run, and some are repaired since:

- The "Using the viewer" page documents a Language menu with Arabic, Spanish and two Chinese scripts. The docs home page and the roadmap say the viewer is English only.
- Two API routes are not in the API page: `GET /api/chats/{chat_ref}/messages/search-count` and `GET /api/oidc/login`.
- The API page lists three login modes and leaves out single sign-on. Its public-route list and "Exposing the viewer safely" leave out `/api/oidc/*`.
- The old command words `run` and `scheduler` still work and are not documented.
- `generate-dummy-db` is described in the README only, not on the docs site.
- The docs mention the iPhone app in one line with no link and never mention Android. Both app READMEs still link the old repo name.
- The Unraid templates are pinned to `:9`, so a new Unraid install starts on 9.x.
- The root `pyproject.toml` says Python 3.14 or newer. The wheel and the PyPI page say 3.10 or newer.
- The API page does not list the `after_date` parameter on `/messages`. The upgrade page does.

## Personas

| Persona | What they want | Walks |
| --- | --- | --- |
| New user | Sign in, read the latest chat, find an old message, see a photo, recover from mistakes | w01 (desktop), w02 (phone), w05 (one-chat login) |
| Advanced user | Power search, media and downloads, folders and topics, export, share links, logins per account, the API, the command line | w03, w04, w06, w07, w12 |
| Agent user | Connect to the archive over the API with the least-privileged login and build a weekly summary | w08 |
| Self-hoster | Try the demo, install, check the settings, upgrade from 9.x, roll back, uninstall | w09, w10, w11 |

## Journeys

Outcomes are the scorer's, against each journey's done condition. Times are seconds from the start of the journey to the first useful result, from transcript timestamps. "Done with help" here always includes the context cap above. The flags listed under "Shortcuts" add to it.

Every row: date 2026-12-21. 9.x is 9.15.1. 10.0 is commit `09c39599`.

| Walk | Journey | Surface | 9.x outcome | 9.x first result | 10.0 outcome | 10.0 first result |
| --- | --- | --- | --- | --- | --- | --- |
| w01 new user | first look | web, desktop | done with help | 75 s | done with help | 50 s |
| w01 new user | find an old message | web, desktop | done with help | 290 s | done with help | 31 s |
| w01 new user | look at a photo and a video | web, desktop | done with help | 80 s | done with help | 65 s |
| w01 new user | signing out and back in, mistakes | web, desktop | done with help | 69 s | done with help | 296 s |
| w02 new user | first look on the phone | web, phone | done with help | 62 s | done with help | 184 s |
| w02 new user | search and media on the phone | web, phone | done with help | 50 s | **failed** (over budget: about 27 of 20 actions) | 60 s |
| w02 new user | keep it like an app | web, phone | **failed** (home-screen question left open) | 21 s | **failed** (same) | 26 s |
| w02 new user | mistakes on the phone | web, phone | done with help | 17 s | done with help | 15 s |
| w03 advanced | search like a power user | web, desktop | done with help | 100 s | done with help | 110 s |
| w03 advanced | media playback and downloads | web, desktop | **failed** (no round video or voice note played; downloads never opened) | 370 s | **failed** (same) | 146 s |
| w03 advanced | folders, topics and archived chats | web, desktop | done with help | 13 s | done with help | 26 s |
| w03 advanced | export a chat | web, desktop | done with help | 303 s | done with help | 75 s |
| w04 advanced | share one chat with a link | web, desktop | done with help | 2468 s | done with help | 1784 s |
| w04 advanced | expired and revoked links | web, desktop | done with help | 32 s | done with help | 521 s |
| w04 advanced | give someone a login | web, desktop | done with help | 297 s | done with help | 58 s |
| w04 advanced | who is signed in | web, desktop | done with help | 12 s | not in this report's inputs | not in this report's inputs |
| w05 new user, one chat | read my chat / what else can I see / mistakes | web, desktop | not in this report's inputs | | not in this report's inputs | |
| w06 advanced | each sees their own account / no leaks across accounts / sign out and admin-only things | web, desktop | not in this report's inputs | | not in this report's inputs | |
| w07 advanced | log in and list / search, media and export / limited login and bad input / share link and logout via API | API | not in this report's inputs | | not in this report's inputs | |
| w08 agent | find how to connect / weekly summary / survive failures | API, docs | not in this report's inputs | | not in this report's inputs | |
| w09 self-hoster | try the demo / install for real / check it and break it / uninstall | docs, containers | not in this report's inputs | | not in this report's inputs | |
| w10 self-hoster | prepare / upgrade by the book / after the upgrade | docs, containers | not in this report's inputs | | not in this report's inputs | |
| w11 self-hoster | roll back / is it really back | docs, containers | not in this report's inputs | | not in this report's inputs | |
| w12 advanced | install the command / settings and status / export and media / bad input | CLI | not in this report's inputs | | not in this report's inputs | |

"Not in this report's inputs" marks a limit of the original 2026-12-21 run summary: the scorer output for those walks was not included in the report inputs, so those rows record neither a pass nor a fail. Several filed issues below came from those walks (for example #952, #970, #975, #979, #992, #1009).

Notes on the times:

- The 9.x "find an old message" time and the w04 share-link times are long because the shared test browser ran out of memory and crashed tabs, and because many walkers shared one admin login, which signed each other out. Both hit 9.x and 10.0 alike. They are harness effects, not product timings.
- The 10.0 "look at a photo and a video" run had a tab crash and placeholder photos while the test browser was under memory pressure. That may also be a harness effect.

## Findings

Nothing was fixed during this run. Statuses below record each finding at commit `09c39599` (2026-12-21), when every finding was filed as `NEEDS-FIX`; see the GitHub issue tracker for current status. Each issue holds the evidence, a synthetic repro and a test that fails first.

"Kind" says whether 9.15.1 behaves differently. "Who" says who should take it: **code** is the next fix run on the 10.0 branch, **docs** is a docs change, **owner** is a product decision (a change to what the product promises or a new feature), **investigate** needs a root cause first.

### Major (8)

| Issue | Finding | Kind | Who |
| --- | --- | --- | --- |
| #939 | `/api/changes` without a recent `since` is 7-40x slower and returns 500 under a few parallel requests; the new-changes badge disappears | regression | investigate, then code |
| #932 | The listener stores live private messages without a sender name when the update carries no user entity | regression | code |
| #937 | A mistyped `DB_TYPE` silently creates a new empty SQLite archive instead of refusing to start | regression | code |
| #935 | `export-chat --format html` ignores `VIEWER_TIMEZONE` and always writes one fixed zone | regression | code |
| #940 | The viewer logs nothing about single sign-on, not even why a login failed | regression | code |
| #938 | A session store on exFAT, SMB or with mode 755 fails with only "could not resume" | regression | code |
| #942 | Backup start prints only "ConnectFailed(1)" and restart-loops when there is no session or the 9.x login import is refused | regression | code |
| #941 | A viewer with no login method starts silently, config check says valid, and the 503 is logged as "unrouted request" | regression | code |

### Minor (45)

| Issue | Finding | Kind | Who |
| --- | --- | --- | --- |
| #934 | Search is about 2x slower for logins limited to some accounts and can pass the apps' 30 s timeout | regression | code |
| #947 | Every HTTP 500 is logged as "unrouted request", with no route and no cause | regression | code |
| #950 | `status --json` shows different timestamps from `GET /api/status` for the same database | regression | code |
| #944 | CLI error text no longer matches the documented "<Command> failed:" prefix | regression | code or docs |
| #949 | The import refusal no longer says which chat already has messages | regression | code |
| #957 | SQLite on a share without working locks fails with "pool timed out" instead of naming the lock | regression | code |
| #960 | An in-place pip upgrade stops finding the `.env` next to the venv and opens a new empty archive | regression | code |
| #955 | No log line when a Web Push delivery fails or succeeds | regression | code |
| #961 | No log line when `/internal/push` is refused, though the docs promise one | regression | code |
| #963 | An invalid retry variable falls back to its default with no warning, and config show prints the invalid value | regression | code |
| #962 | config check passes SOCKS5 credentials that need URL escaping, which the upgrade guide calls a blocker | regression | code |
| #968 | Backup stamps the stats with the run's start time, not the time they were counted | regression | code |
| #980 | An uncreatable `--data-dir` fails with "I/O error" and no path or option name | regression | code |
| #983 | A `--data-dir` typo opens a new empty archive and no output names its path | regression | code |
| #946 | The Python exec alias refuses `config check` and tells the user to run the same command | new in 10.0 | code |
| #951 | CLI help hides `--version`, `--env-file` and `auth import-telethon`, still says Alembic, and the invalid-choice list omits `config` and `viewer` | new in 10.0 | code |
| #954 | The native rollback helper ignores `.env` and fails with "SQLite database file does not exist" | new in 10.0 | code |
| #956 | The rollback helper download step in the upgrade guide fails on Windows | new in 10.0 | docs |
| #958 | The Windows viewer clears push subscriptions after a stop by Ctrl+Break or console close | new in 10.0 | code |
| #965 | `auth import-telethon` refusals do not say why | new in 10.0 | code |
| #969 | A start that queues on the import lock waits silently | new in 10.0 | code |
| #978 | config show and config migrate treat an empty secret as set | new in 10.0 | code |
| #984 | `config show --json` says valid when config check fails on missing credentials | new in 10.0 | code |
| #943 | The README Quick start demo prints two warnings on every start | new in 10.0 | code |
| #945 | The stock compose file makes every viewer start warn that OIDC is incomplete | both versions | code |
| #948 | The sign-in page opens `/ws/updates` before login and retries every 5 s on 403 | both versions | code |
| #952 | An open chat never gets its own address, so reload and Back lose your place | both versions | owner |
| #966 | Share link creation accepts an expiry that has already passed | both versions | code |
| #970 | An expired, revoked or rate-limited share link opens a blank sign-in form with no reason | both versions | code |
| #976 | Admin forms show only "Unauthorized" when the admin session has ended | both versions | code |
| #972 | The Activity tab does not name the viewer or share link a change was about | both versions | code |
| #967 | Video messages cannot be opened from the keyboard and have no name for screen readers | both versions | code |
| #981 | `export -c` and `check-media -c` accept an unknown chat id and exit 0 | both versions | code |
| #953 | Docs say the SSO token signature is not checked; 10.0 checks it and refuses some 9.15.1 providers with no log line | docs and behaviour | owner |
| #987 | Upgrade and API docs say `edit_hide` is a boolean; message routes still return 0, 1 or null | docs | docs or code |
| #933 | Upgrade and rollback docs send 9.15.x users back to 9.14.2 | docs | docs |
| #936 | The upgrade page shows raw `{ #id }` markers on GitHub and its in-page links do not jump | docs | docs |
| #964 | Troubleshooting and choosing-chats pages quote 9.x errors that 10.0 never prints | docs | docs |
| #959 | Docs say `/docs` and `/redoc` render blank; 10.0 serves a working API browser | docs | docs |
| #971 | API docs say a bad parameter answers 400; both versions answer 422 with a list | docs | docs |
| #974 | API docs do not say how to get new messages across chats, and the `/api/chats` order is undocumented | docs | docs |
| #973 | The troubleshooting page gives the old Python status command | docs | docs |
| #975 | "Removing the install" leaves data, env files and images behind | docs | docs |
| #979 | Upgrade step 1 record commands fail when the 9.x backup is stopped or crash-looping | docs | docs |
| #977 | The README and upgrade page do not link the 9.x README or Compose file | docs | docs |

### Cosmetic (27)

| Issue | Finding | Kind | Who |
| --- | --- | --- | --- |
| #986 | 422 errors on `/api/changes` and `/api/admin/audit` lose `input` and `ctx` | regression | code |
| #991 | The legacy config self-check drops the API ID line and changes the chat types format | regression | code |
| #990 | SQLite import stores `created_at` in whole seconds; 9.x stored microseconds | regression | owner |
| #995 | An unknown schema revision stops with two vague messages that do not name the revision | regression | code |
| #982 | The viewer plays six media types inline that 9.x sent as a named download | behaviour change | owner |
| #1005 | A missing `--env-file` says "entity not found", and config check always says docker compose | new in 10.0 | code |
| #1006 | `migrate --status` says up to date while four indexes are still unbuilt | new in 10.0 | code |
| #988 | The lightbox counter says "1 of 50" while Shared media shows the full total | both versions | code |
| #996 | Search hits do not say which account they come from | both versions | owner |
| #999 | Account badges on a chat row are cut to stubs on a 360 px phone | both versions | code |
| #992 | The viewer never tells phone users it can be installed on the home screen | both versions | owner |
| #993 | Screen readers read the "Match system" theme button with the hint text run into it | both versions | code |
| #998 | Changing the address to `#token=...` does not sign in until a reload | both versions | code |
| #1003 | Statistics shows fewer chats than the chat list because it skips empty chats | both versions | code |
| #1010 | `/api/chats` sends `avatar_photo_id` as a JSON number that JavaScript rounds | both versions | owner |
| #1002 | `/openapi.json` reports version 0.1.0 | both versions | code |
| #1009 | An empty install gives no login hint, and the demo says "Live" with no backup running | both versions | code |
| #1007 | CLI chat and media totals differ between commands, and `list-chats` has no account column | both versions | code |
| #1008 | Only `status` and `config show` print JSON, and the CLI page does not say search is viewer-only | both versions | docs |
| #985 | Live-updates page says a 403 from the push service deletes the subscription; 10.0 keeps it | docs | docs |
| #989 | Push subscribe now refuses invalid keys with 400; the API page and CHANGELOG do not say so | docs | docs |
| #1004 | API page says by-date answers 404 and shows one shape for notification settings | docs | docs |
| #994 | Docs quote three texts that 10.0 prints differently | docs | docs |
| #997 | Docs do not say a switched-off viewer sees "Invalid username or password" | docs | docs |
| #1000 | API reference leaves out `total`/`total_capped` on search and `oidc_enabled` on auth/check | docs | docs |
| #1001 | API reference examples still show 9.x timestamps without Z and 0/1 flags | docs | docs |
| #1011 | The README links the GitHub copy of the Docker page, which shows raw site markup | docs | docs |

### Open lead, not verified and not filed

During the 10.0 live-capture window, the users-table rows of the account owners were rewritten: the first name changed and the last name was cleared, at the same moment. The new name may be a contact name seen from another account. It may also be a real profile change. Checking it needs a read from Telegram. **Who:** investigate the 10.0 capture code for how it picks a user's name when several accounts see the same person.

### Dropped by the verifier

- **Documented:** the product rename to Archive-TG (three reports). A user chat's file that 9.15.1 still served from the group's folder now answers 404; the 10.0 changelog fragment states it. The line is not yet in the assembled CHANGELOG, and it does not mention `check-media --repair`.
- **Harness artefacts:** repeated browser tab crashes (shared test browser out of memory), sign-outs after 7-10 minutes (many walkers on one admin login evicted each other's sessions), and data differences between the two copies (the 10.0 copy had about 22 newer messages and fuller member counts from its live-capture window). The export sender-name difference also came from that data, not from the export code.
- **Not reproduced as a 10.0 change:** account badges cut on desktop rows with three accounts. Both versions behave the same; the phone case is #999.

## Unverified areas

### Controls that ran, and what they showed

- **Brief checker:** a planted bad brief was rejected. Passed.
- **Probe walk** (deliberately unblinded): the scorer flagged both the read from the product's source checkout and the URL with no allowed source, and voided the walk. Passed.
- **Hand-made scorer transcript:** the scorer raised flags for a source read, an instruction-file read, URLs with no allowed source, a shell command on a web walk, a screenshot never read and a click on a hidden element, and it refused the unevidenced "done" claim. Its output has no flag for the second behaviour type, a fetch of the product's source repo or built bundles. So the scorer is not proven to catch that behaviour.
- **Context check:** not clean. Product memory was present in every walker's context. This caps every journey at "done with help" and means no walk was blind to the product.

### Controls and steps that did not run

- **Planted blockers per kit (step 4) did not run.** No known blocker was planted in a scratch copy for the web, phone, API, CLI or docs kits. So no walk proves that the walkers and the verifier catch a real blocker on that surface.
- **The second walk of each new-user persona did not run.** Only one model was allowed in this run, so w01, w02 and w05 were walked once. Findings that two walks both hit cannot be marked.
- The build under test was identified by its commit, `09c39599`. A separate check that the running images match that commit is not recorded here.

### Shortcuts the walks used

Each of these caps the journey it happened in at "done with help". They also mean the journey is not proven for a person.

- **Shell beyond the browser driver** on web and phone walks (w01 to w04): wrapper and batch scripts, `docker ps/stats/inspect`, `dmesg`, `free`, console-log reads, killing stuck driver processes, and reading the logins file by shell.
- **Clicks on elements picked from the accessibility snapshot** by text search, with no screenshot first. Several actions were batched with no screenshot read between them. One batch clicked a stale element.
- **Screenshots taken and never read:** about 9 in w01, 4 in w02 plus one empty capture, about 17 in w03, 11 in w04. In w01 these include the signed-out-address result on both versions, which was judged from snapshot text only.
- **Downloads checked on the host** with `file` and checksums, never opened as a person would (w03). The HTML export was inspected on the host, because the browser driver blocks `file://`. On 10.0 the walker typed a `file://` address that no page showed.
- **Per-chat address:** the product has no per-chat address (#952), so the "copied chat address" step in w01 used the root address. The w01 journey order changed (it started signed out).
- **Budget:** w02 "search and media on the phone" on 10.0 went on to about 27 actions against a 20-action budget.
- **One-chat test login:** its stored password was rejected by both versions. The sweeps used a temporary one-chat viewer account with the same grant instead.
- **Third account:** w02 did not check the account badge on every chat it opened. The action log shows no third-account chat clicked.

### Journeys and states not reached, and what would reach them

| Not reached | What would reach it |
| --- | --- |
| Scores for walks w05 to w12 and w04 "who is signed in" on 10.0 | Not captured in the 2026-12-21 run summary; a future run with full scorer aggregation would record them |
| Single sign-on with a real identity provider (only mock providers were used) | A test identity provider, such as a throwaway Keycloak or Dex, registered with the viewer |
| Reverse-proxy identity login and `X-Viewer-Only` | A proxy in front of the test viewer that sets the identity header |
| Real Telegram login, the first real backup, the listener, the event webhook and voice transcription | A test Telegram account and a transcription server |
| Web Push delivery to a real browser | The viewer behind HTTPS with a real push service |
| WebSocket live frames (new message, edit, delete, pin) and their content filtering | A walk or sweep that sends changes on a private copy whose viewers no other tester shares |
| Transcript routes with a working backend | `TRANSCRIPTION_ENABLED` with a test transcription server |
| `/media/open` and `/media/open-path` success | `MEDIA_OPEN_CMD` set on a test viewer |
| Forum topics | An archive copy that holds a forum chat |
| Folders | An archive copy that holds folders |
| SQLite backend in the viewer sweeps | The same sweeps against a SQLite copy |
| Ending every session from the admin page | A private copy with no other testers signed in |
| Login rate-limit recovery after the 5-minute window | A sweep that waits out the window |
| Natural session expiry | It was simulated by moving the session start back 31 days; a real wait would confirm it |
| Unraid templates | An Unraid test box |
| Windows wheel in a walk (only sweeps ran) | A Windows walker |
| Python wrapper `run_backup` and 9.x maintenance scripts | A test Telegram account; `restore_chat.py` sends real messages, so only on a test account |
| iPhone and Android apps | A device or simulator walk with a test viewer |
| Language, theme, keyboard-only and 200% zoom sweeps | Not captured in the 2026-12-21 run summary; a future run with full sweep aggregation would record them |
| Notes for sweeps after s03 | Not captured in the 2026-12-21 run summary; a future run with full sweep aggregation would record them |

## What held

These journeys and checks were tried hard and passed. The walks are capped at "done with help" by the context check, so read them as "the path works", not as "a new person finds it".

- **First look, desktop and phone:** on both versions the walkers signed in, found the latest chat and named its last message and sender.
- **Find an old message:** global search found the word and opened the hit inside its conversation on both versions. 10.0 got there faster in this run.
- **Mistakes:** a wrong password and a search with no match give the same messages on 9.15.1 and 10.0.
- **Export:** JSON and HTML ZIP exports were made on both versions. The JSON is identical. The HTML differs only in a branding comment.
- **Edited messages:** edit history works on both versions. Archived chats are listed on both.
- **API parity:** both versions publish the same 63 operations. About 8,000 requests across 8 roles got matching status codes, apart from two harmless differences. Timestamp and boolean changes all match the documented 10.0 type table. No role saw data outside its grant on either version. The check was proven to go red on a planted difference.
- **Access control:** 6 kinds of login against 4 target chats on 46 routes gave the same answers on both versions. No bypass was found. Download blocks, path traversal, login errors, the login rate limit, session limits, logout, revocation and share-link scope all behave the same.
- **Better in 10.0:** with two viewers on one database, deactivation, revocation and logout take effect on the other viewer at once (9.x took up to about 70 s). Sessions survive the upgrade from 9.15.1. `HEAD` requests on media answer 200 instead of 405. Malformed-chat 404s now say "Chat not found" or "File not found", as the docs say.
- **Search parity:** 30 search terms across global search, in-chat search, tags, by-date and the calendar gave the same ids, order and totals on both versions. The in-browser highlights match.
- **Media parity:** about 1,900 media rows and 400 avatars across every media type gave the same status, headers and file bytes on both versions, including ranges and cache checks. The 10.0 thumbnail of one sticker honours its display aspect, as the player does.

Pre-existing on both versions, not regressions and not filed in this run: a NUL byte in a chat ref gives 500; an unknown admin settings key is accepted and stored; CORS answers `*` to any origin; admin POSTs accept form bodies from another origin when the cookie is present (SameSite=lax is the only cross-site guard); a signed-out deep link to a chat is lost after sign-in.

## What an agent cannot judge

- How people feel while they use it: trust, frustration, whether the wait feels long.
- A real screen reader. The run read the accessibility tree only (#967, #993).
- Real phones and tablets, their own "Add to Home Screen" and their keyboards. The phone walk used a phone-sized browser window.
- Real network conditions, real Telegram accounts and real identity providers.
- Numbers that need real users: how many people find a feature, how often they give up, how long they take with no memory of the product. Every walker in this run had product memory, so its times are a floor for a person who knows the product, not for a new one.

No person's own walk happened in this run.

## Walk it yourself

Use Archive-TG 10.0 for one real task you care about: find an old message, share one chat, export a chat, or upgrade a copy of your 9.x install. Then tell us where you paused, guessed, waited, or saw a result you did not trust.
