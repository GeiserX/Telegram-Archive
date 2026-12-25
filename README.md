<p align="center">
  <img src="https://raw.githubusercontent.com/GeiserX/Archive-TG/main/docs/images/banner.svg" alt="Archive-TG" width="900"/>
</p>

<p align="center">
  <a href="https://github.com/GeiserX/Archive-TG/releases"><img src="https://img.shields.io/github/v/release/GeiserX/Archive-TG?style=flat-square" alt="Release"></a>
  <a href="https://github.com/GeiserX/Archive-TG/actions/workflows/rust.yml"><img src="https://img.shields.io/github/actions/workflow/status/GeiserX/Archive-TG/rust.yml?style=flat-square&label=tests" alt="Tests"></a>
  <a href="https://github.com/GeiserX/Archive-TG/blob/main/LICENSE"><img src="https://img.shields.io/github/license/GeiserX/Archive-TG?style=flat-square" alt="License"></a>
  <a href="https://hub.docker.com/r/drumsergio/telegram-archive"><img src="https://img.shields.io/docker/pulls/drumsergio/telegram-archive?style=flat-square&logo=docker" alt="Docker Pulls"></a>
  <a href="https://codecov.io/gh/GeiserX/Archive-TG"><img src="https://codecov.io/gh/GeiserX/Archive-TG/graph/badge.svg" alt="Coverage"></a>
  <a href="https://owndata.club/projects/telegram-archive/"><img src="https://owndata.club/assets/badge/member.svg" alt="Member of OwnDataClub"></a>
</p>

Archive-TG (formerly Telegram Archive) backs up one or more Telegram accounts to a machine you host. It saves messages, media, edits and deletions to SQLite or PostgreSQL on your own disk. A web viewer, which never talks to Telegram, lets you read and search what it saved.

Telegram Desktop's own export is a one-off file with no earlier versions and no deleted messages; this runs on a schedule, keeps earlier versions and can import that export too. With `LISTEN_DELETIONS=true` and the real-time listener running, it also marks deleted messages and keeps them.

<p align="center"><img src="https://raw.githubusercontent.com/GeiserX/Archive-TG/main/docs/images/screenshots/chat-desktop.png" alt="A group chat in the viewer, with a pinned message, a four-photo album, replies and reactions" width="880"></p>

In 10.0 the backup and viewer share one native Rust program. Run `archive-tg schedule` to archive messages or `archive-tg viewer` to browse them. Each [Docker image](https://geiserx.github.io/Archive-TG/getting-started/docker/) starts its own command. You can also [install the native program from PyPI](https://geiserx.github.io/Archive-TG/getting-started/pip/).

With pip, install `telegram-archive`. To upgrade 9.x in place, run `python -m pip install -U "telegram-archive<11"`. The PyPI package `archive-tg` has no files of its own: it installs the same version of `telegram-archive`.

To stay on Python 9.x, pin both images to `:9` (see the [9.x README](https://github.com/GeiserX/Telegram-Archive/blob/v9.16.2/README.md) and [9.x Compose file](https://github.com/GeiserX/Telegram-Archive/blob/v9.16.2/docker-compose.yml)). Read [Upgrading to 10.0](https://geiserx.github.io/Archive-TG/operations/upgrading/#upgrading-to-100) before switching.

## Android testers wanted

**We need your help.** If you find Archive TG useful, please join the Google Play test of [its Android app](https://github.com/GeiserX/Archive-TG-Android). Google only lets us publish it after 12 people have been in the test for 14 days in a row.

1. Join the [testers group](https://groups.google.com/g/geiserx-android-testers) with the Google account you use in the Play Store.
2. Open the [test page](https://play.google.com/apps/testing/io.github.geiserx.tgarchive) with the same account and tap **Become a tester**.
3. Tap **download it on Google Play**, install the app, and keep it installed until the test ends.

More details and help: [issue #1137](https://github.com/GeiserX/Archive-TG/issues/1137).

## Features

- Saves new messages, their media, edits and reactions the moment they happen, and runs a daily full pass that fetches only what is new to fill in anything the live connection missed.
- Keeps the earlier text of every edit it sees. With `LISTEN_DELETIONS=true` and the real-time listener running, it also marks deleted messages and keeps their text and media. That is the default `DELETION_MODE=soft`. `DELETION_MODE=hard` removes them from the archive instead.
- Saves photos, videos, voice notes, stickers, documents and link previews once each, however many chats share them, and skips files over a size you set.
- Reads like Telegram: chats, forum topics, folders, archived chats, reactions, pinned messages, polls and shared media, with search across every chat.
- Shows what Telegram no longer does: a What changed feed of deletions, edits and new transcripts, and the earlier profile photos of every chat.
- Backs up several accounts into one archive, and imports Telegram Desktop exports.
- Turns voice messages into searchable text through a transcription server you run or rent.
- Gives other people a login to chosen chats or a share link that opens one chat, and sends browser notifications for new messages.
- Twelve themes, including one that follows the system light or dark setting, on a viewer that works on a phone.
- Stores the archive on your disk in SQLite or PostgreSQL. Both images run on amd64 and arm64 as UID 1000, with a read-only root and all capabilities dropped in the Compose example.

## Quick start

Try the viewer with generated chats and media before connecting an account. Both images run as UID 1000. Give the generator one disposable volume at `/data` so it can rename files into `/data/backups` on the same filesystem.

```bash
demo=$(docker volume create)
docker run --rm --network none --read-only --tmpfs /tmp -v "$demo:/data" --entrypoint generate-dummy-db \
  drumsergio/telegram-archive:10.0.0 --data-dir /data
docker run --rm --read-only --tmpfs /tmp -p 127.0.0.1:8000:8000 -v "$demo:/data" \
  -e ALLOW_ANONYMOUS_VIEWER=true drumsergio/telegram-archive-viewer:10.0.0
```

Open [the demo](http://127.0.0.1:8000). Anonymous access is for this disposable volume only. Stop the viewer with Ctrl+C, then remove the demo with `docker volume rm "$demo"`.

For your own archive you need Docker Compose, and an `api_id` and `api_hash` for your account from [my.telegram.org/apps](https://my.telegram.org/apps). [Configure the two services](https://geiserx.github.io/Archive-TG/getting-started/docker/#rust-services) with separate settings and pin both images to `10.0.0`. Each account owner approves the Telegram login. Run one backup and check its result before starting the scheduler. [Run with Docker](https://geiserx.github.io/Archive-TG/getting-started/docker/) has every step, and [Run on Unraid](https://geiserx.github.io/Archive-TG/getting-started/unraid/) covers Unraid.

## Documentation

The full documentation is at [geiserx.github.io/Archive-TG](https://geiserx.github.io/Archive-TG/).

- Get started: [Run with Docker](https://geiserx.github.io/Archive-TG/getting-started/docker/), [Run on Unraid](https://geiserx.github.io/Archive-TG/getting-started/unraid/), [Log in to Telegram](https://geiserx.github.io/Archive-TG/getting-started/telegram-login/), [Your first backup](https://geiserx.github.io/Archive-TG/getting-started/first-backup/), [Install from PyPI](https://geiserx.github.io/Archive-TG/getting-started/pip/)
- Configuration: [Choosing chats](https://geiserx.github.io/Archive-TG/configuration/choosing-chats/), [Media downloads](https://geiserx.github.io/Archive-TG/configuration/media/), [Schedule and backup tuning](https://geiserx.github.io/Archive-TG/configuration/schedule/), [Multiple accounts](https://geiserx.github.io/Archive-TG/configuration/multiple-accounts/), [Real-time listener](https://geiserx.github.io/Archive-TG/configuration/listener/), [Event webhook](https://geiserx.github.io/Archive-TG/configuration/event-webhook/), [Voice transcription](https://geiserx.github.io/Archive-TG/configuration/transcription/), [SQLite and PostgreSQL](https://geiserx.github.io/Archive-TG/configuration/database/)
- Viewer: [Using the viewer](https://geiserx.github.io/Archive-TG/viewer/using-the-viewer/), [Logins, viewer accounts and share links](https://geiserx.github.io/Archive-TG/viewer/access/), [Themes and wallpaper](https://geiserx.github.io/Archive-TG/viewer/themes/), [Live updates and notifications](https://geiserx.github.io/Archive-TG/viewer/live-updates/), [Exposing the viewer safely](https://geiserx.github.io/Archive-TG/viewer/exposing/)
- Operations: [Upgrading](https://geiserx.github.io/Archive-TG/operations/upgrading/), [Backing up the archive](https://geiserx.github.io/Archive-TG/operations/backup-and-restore/), [Import and maintenance tasks](https://geiserx.github.io/Archive-TG/operations/maintenance/), [Monitoring and troubleshooting](https://geiserx.github.io/Archive-TG/operations/troubleshooting/)
- Reference: [Glossary](https://geiserx.github.io/Archive-TG/reference/glossary/), [Environment variables](https://geiserx.github.io/Archive-TG/reference/environment-variables/), [Command line and Python API](https://geiserx.github.io/Archive-TG/reference/cli/), [HTTP API](https://geiserx.github.io/Archive-TG/reference/api/)
- [Development](https://geiserx.github.io/Archive-TG/development/) and the [Roadmap](https://geiserx.github.io/Archive-TG/roadmap/)
- [Useful tools & discounts](https://geiserx.github.io/Archive-TG/tools/)

Release notes are in the [changelog](https://github.com/GeiserX/Archive-TG/blob/main/docs/CHANGELOG.md). Open an [issue](https://github.com/GeiserX/Archive-TG/issues) for bugs and questions; the [troubleshooting page](https://geiserx.github.io/Archive-TG/operations/troubleshooting/#reporting-a-bug) says what to include. Report security problems through the [security policy](https://github.com/GeiserX/Archive-TG/blob/main/SECURITY.md), never in a public issue.

## Useful tools & discounts

If you are self-hosting Archive-TG or keeping an off-site copy of your archive, these tools and discounts pair well with it:

- **[pCloud](https://partner.pcloud.com/r/159820)** — off-site encrypted cloud storage for your Telegram archives. Encrypt the copy before you upload it: it holds the Telegram session files.
- **[Hostinger VPS](https://www.hostinger.com/vps-hosting?REFERRALCODE=ZETQINFOOMAB)** — a Linux server to run the backup and the viewer with Docker; **up to 20% off** your first 12+ month plan (new customers) with code `ZETQINFOOMAB`.
- **[Railway](https://railway.com?referralCode=QfZlHJ)** — runs the containers as a managed service from Git or Docker; **$20 credit** when you upgrade to a paid plan.
- **[Unraid](https://unraid.net/pricing?via=b4de8c)** — NAS and Docker/VM OS to run the backup and the viewer on your own home server; both install from the Community Applications tab, as in [Run on Unraid](https://geiserx.github.io/Archive-TG/getting-started/unraid/).
- **[CashPilot](https://github.com/GeiserX/CashPilot)** — another project by the same author: a self-hosted dashboard that puts idle homelab hardware to work.
- More tools and discounts across GeiserX projects: **[geiserx.github.io/referrals](https://geiserx.github.io/referrals/)**.

<sub>Some links above may be affiliate links — if you use them, the author may earn a small commission at no extra cost to you, which helps keep Archive-TG maintained. Direct support: [GitHub Sponsors](https://github.com/sponsors/geiserx) · [Buy Me a Coffee](https://www.buymeacoffee.com/geiser).</sub>

## License

[GPL-3.0-or-later](https://github.com/GeiserX/Archive-TG/blob/main/LICENSE). The backup uses grammers.
