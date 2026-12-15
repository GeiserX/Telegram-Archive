---
hide:
  - navigation
---

# Archive-TG { .ta-visually-hidden }

<p align="center">
  <img src="images/banner.svg" alt="Archive-TG" width="100%">
</p>

<p align="center">
  <a href="https://hub.docker.com/r/drumsergio/archive-tg"><img alt="Docker Pulls" src="https://img.shields.io/docker/pulls/drumsergio/archive-tg?style=flat-square&logo=docker"></a>
  <a href="https://github.com/GeiserX/Archive-TG/stargazers"><img alt="GitHub Stars" src="https://img.shields.io/github/stars/GeiserX/Archive-TG?style=flat-square&logo=github"></a>
  <a href="https://github.com/GeiserX/Archive-TG/releases"><img alt="Release" src="https://img.shields.io/github/v/release/GeiserX/Archive-TG?style=flat-square"></a>
  <a href="https://github.com/GeiserX/Archive-TG/blob/main/LICENSE"><img alt="License: GPL-3.0-or-later" src="https://img.shields.io/github/license/GeiserX/Archive-TG?style=flat-square"></a>
</p>

---

**Archive-TG** backs up one or more Telegram accounts to a machine you host, in Docker or from the [Python package](getting-started/pip.md). Telegram Desktop's one-time export omits earlier versions and deleted messages. Archive-TG runs on a schedule, fetches new messages and keeps the edits and deletions it sees. Start with [Run with Docker](getting-started/docker.md), then [Using the viewer](viewer/using-the-viewer.md). Only the backup talks to Telegram. The viewer reads the archive and can write viewer state.

To run the Rust backup and viewer, [build the Docker images](getting-started/docker.md#rust-images) or [install both executables](reference/cli.md#rust-binaries). If you already have a Python archive, [rehearse the move](operations/upgrading.md#moving-to-rust) before you change any mounts.

<div class="grid cards" markdown>

-   :material-docker: **[Run with Docker](getting-started/docker.md)**

    ---

    Choose the matching backup and viewer, then [log in to Telegram](getting-started/telegram-login.md).

-   :material-play-circle-outline: **[Your first backup](getting-started/first-backup.md)**

    ---

    Follow the first run, see what a finished one looks like, and pick the settings to change next.

-   :material-monitor-cellphone: **[Using the viewer](viewer/using-the-viewer.md)**

    ---

    Read chats, search messages, browse shared media and see what changed since the last run.

-   :material-format-list-bulleted: **[Environment variables](reference/environment-variables.md)**

    ---

    Every setting, its default and what it changes.

</div>

## The viewer

![A group chat in the viewer, with a pinned message, a four-photo album, replies and reactions, in the Telegram Day theme](images/screenshots/chat-desktop.png)

<div class="ta-phone-gallery" markdown>
<figure markdown>
![The same group chat on a phone](images/screenshots/chat-mobile.png)
<figcaption>On a phone</figcaption>
</figure>
<figure markdown>
![A message deleted in Telegram, kept in the archive with its text and a deleted mark](images/screenshots/chat-deleted-mobile.png)
<figcaption>Deletions kept</figcaption>
</figure>
<figure markdown>
![The edit history of a message edited twice, each version with its time](images/screenshots/edit-history-mobile.png)
<figcaption>Every edit kept</figcaption>
</figure>
<figure markdown>
![The group chat in the Telegram Night theme](images/screenshots/chat-mobile-dark.png)
<figcaption>Telegram Night</figcaption>
</figure>
</div>

The viewer looks and works like the Telegram app, with the archive behind it: chats, folders, forum topics, search, shared media and an info panel. What Telegram no longer shows, it keeps and marks: a [deleted message](viewer/using-the-viewer.md#deleted-messages) stays with its text, an [edited message](viewer/using-the-viewer.md#reactions-edits-and-deletions) keeps its earlier versions, and [What changed](viewer/using-the-viewer.md#what-changed) lists every deletion, edit and new transcript. [Logins, viewer accounts and share links](viewer/access.md) covers who can open which chats, [Themes and wallpaper](viewer/themes.md) the twelve themes, and [Exposing the viewer safely](viewer/exposing.md) a reverse proxy in front of it.

## What it saves

- Messages with their formatting, replies, forwards, reactions, pinned messages, polls and service messages.
- Every edit, with the earlier text, and every deletion, kept and marked. See [Catching changes to older messages](configuration/schedule.md#catching-changes-to-older-messages).
- Photos, videos, voice notes, audio, round videos, GIFs, stickers, documents and link previews, each file stored once. Files over 100 MB are skipped by default. See [Media downloads](configuration/media.md).
- Forum topics, Telegram folders, archived chats, avatars and earlier profile photos.
- [Several accounts](configuration/multiple-accounts.md) in one archive, [transcripts](configuration/transcription.md) of voice messages, and [imports](operations/maintenance.md) of Telegram Desktop exports. Bot chats are skipped unless you [add them](configuration/choosing-chats.md).

## How it runs

```mermaid
flowchart TB
    TG[Telegram]
    subgraph backup [Backup container]
        SCH[Scheduler]
        CL[One client per account]
        LI[Real-time listener]
        MIG[Migrations on start]
    end
    DB[(Database<br/>SQLite by default<br/>PostgreSQL optional)]
    MEDIA[(Media folder)]
    TR[Transcription server, optional]
    subgraph viewer [Viewer container]
        WEB[Web viewer on port 8000<br/>reachable from this machine only]
    end
    BR[Browser]

    TG <--> CL
    SCH --> CL
    LI --> CL
    CL --> DB
    CL --> MEDIA
    MIG --> DB
    backup -.->|audio| TR
    DB --> WEB
    MEDIA --> WEB
    WEB <--> BR
```

- The two native images, `drumsergio/archive-tg` for the backup and `drumsergio/archive-tg-viewer`, share one version number, run on amd64 and arm64, and run as user id 1000. The old names `drumsergio/telegram-archive` and `drumsergio/telegram-archive-viewer` receive the same digests through 10.x.
- The [listener](configuration/listener.md) saves new messages, edits and reactions as they happen. A full backup runs when the container starts, then on a cron [schedule](configuration/schedule.md), once a day by default, to fetch what the listener could not see.
- The archive is [SQLite by default, or PostgreSQL](configuration/database.md). Keep a [recovery copy](operations/backup-and-restore.md) before [upgrading](operations/upgrading.md).

## What it does not do

- It does not save secret chats.
- It cannot recover messages deleted before the first backup.
- It never sends or changes anything in your account. Only the separate restore script posts archived messages back to a chat, as you. See [Command line and Python API](reference/cli.md).
- The viewer is in English only and has no offline mode.

## Privacy

- The archive stays on your own disk. Nothing leaves it unless you turn on one of the three optional features below.
- The logs never contain message text, chat ids, account labels or phone numbers.
- [Transcription](configuration/transcription.md) sends the audio, its file name and its content hash to the server you configure. No message text or chat details go with it.
- The [event webhook](configuration/event-webhook.md) sends each edit or deletion, message text included, to the URL you configure.
- [Web Push](viewer/live-updates.md#what-a-push-contains) with `PUSH_NOTIFICATIONS=full` sends the chat title, the sender and the first 100 characters of each new message through your browser's push service, encrypted for the browser.

## Getting help

- Something broken: read [Monitoring and troubleshooting](operations/troubleshooting.md), then open an issue with the details it lists.
- A security problem: follow the [security policy](https://github.com/GeiserX/Archive-TG/blob/main/SECURITY.md), never a public issue.
- What changed between releases: the [changelog on GitHub](https://github.com/GeiserX/Archive-TG/blob/main/docs/CHANGELOG.md). What is planned: the [Roadmap](roadmap/index.md).
- Terms these pages use: the [Glossary](reference/glossary.md). Scripting against the viewer: the [HTTP API](reference/api.md). Sending a fix: [Development](development.md).

## Useful tools & discounts

Looking for a server to run the backup and the viewer (up to 20% off a Hostinger VPS for new customers), off-site storage for an encrypted copy of the archive, or companion GeiserX tools? See [Tools & Discounts](tools.md).

## License

Archive-TG is released under the [GPL-3.0-or-later](https://github.com/GeiserX/Archive-TG/blob/main/LICENSE) license. The Rust backup uses grammers. The Python backup uses [Telethon](https://github.com/LonamiWebs/Telethon).
