# Choosing chats

These settings decide which chats the backup captures.

[CHAT_IDS]: ../reference/environment-variables.md#chat_ids
[CHAT_TYPES]: ../reference/environment-variables.md#chat_types
[WHITELIST_RESOLVE_DIALOG_LIMIT]: ../reference/environment-variables.md#whitelist_resolve_dialog_limit
[GLOBAL_INCLUDE_CHAT_IDS]: ../reference/environment-variables.md#global_include_chat_ids
[GLOBAL_EXCLUDE_CHAT_IDS]: ../reference/environment-variables.md#global_exclude_chat_ids
[INCLUDE_CHAT_IDS]: ../reference/environment-variables.md#include_chat_ids
[EXCLUDE_CHAT_IDS]: ../reference/environment-variables.md#exclude_chat_ids
[PRIVATE_INCLUDE_CHAT_IDS]: ../reference/environment-variables.md#private_include_chat_ids
[PRIVATE_EXCLUDE_CHAT_IDS]: ../reference/environment-variables.md#private_exclude_chat_ids
[GROUPS_INCLUDE_CHAT_IDS]: ../reference/environment-variables.md#groups_include_chat_ids
[GROUPS_EXCLUDE_CHAT_IDS]: ../reference/environment-variables.md#groups_exclude_chat_ids
[CHANNELS_INCLUDE_CHAT_IDS]: ../reference/environment-variables.md#channels_include_chat_ids
[CHANNELS_EXCLUDE_CHAT_IDS]: ../reference/environment-variables.md#channels_exclude_chat_ids
[GLOBAL_INCLUDE_FOLDER_IDS]: ../reference/environment-variables.md#global_include_folder_ids
[INCLUDE_FOLDER_IDS]: ../reference/environment-variables.md#include_folder_ids
[PRIVATE_INCLUDE_FOLDER_IDS]: ../reference/environment-variables.md#private_include_folder_ids
[GROUPS_INCLUDE_FOLDER_IDS]: ../reference/environment-variables.md#groups_include_folder_ids
[CHANNELS_INCLUDE_FOLDER_IDS]: ../reference/environment-variables.md#channels_include_folder_ids
[PRIORITY_CHAT_IDS]: ../reference/environment-variables.md#priority_chat_ids
[SKIP_TOPIC_IDS]: ../reference/environment-variables.md#skip_topic_ids
[SKIP_MEDIA_CHAT_IDS]: ../reference/environment-variables.md#skip_media_chat_ids
[EXCLUDE_DELETE_EXISTING]: ../reference/environment-variables.md#exclude_delete_existing
[FOLLOW_CHAT_MIGRATIONS]: ../reference/environment-variables.md#follow_chat_migrations

## What is captured by default

Out of the box the backup captures private chats, groups and channels. Chats with bots are skipped.

Every chat falls into one of four types:

| Type | What it covers |
|------|----------------|
| `private` | One-to-one chats with a user who is not a bot |
| `bots` | Chats with a bot account |
| `groups` | Basic groups and supergroups |
| `channels` | Broadcast channels |

[CHAT_TYPES] takes a comma-separated list of the four types above, or `none`. An unknown type stops startup. Bots use the `PRIVATE_` include and exclude lists.

Without Compose, a blank `CHAT_TYPES=` selects no types, and `config check` and `config migrate` warn about it. Write `CHAT_TYPES=none` to make that choice explicit. A whitelist or an include list can still select chats.

The stock Compose file replaces a blank or missing value with `private,groups,channels`, as in 9.x. Only `CHAT_TYPES=none` selects no types there. Set `CHAT_TYPES` in `.env`: Compose hides a value in `telegram.env`. Add `,bots` to include all four types.

## Check each account

Run `telegram-archive config check` with the backup settings to see validation errors, warnings and their totals. Then run `telegram-archive config show` and compare the `TG_ACCOUNT_<N>_*` rows with the global settings. Each row shows the value and its source. For ID lists, the count tells you how many entries you supplied. Neither command counts chats after applying [per-account filters](multiple-accounts.md#per-account-filters).

## Two filter modes

The backup works in one of two modes. [CHAT_IDS] decides which one.

### Whitelist mode

Whitelist mode applies when [CHAT_IDS] is not empty. The backup captures only those chats. It fetches each one directly. It lists your dialogs only in the fallback scan described below. When the listener is on, it also lists all dialogs of the account once at each start, whatever [WHITELIST_RESOLVE_DIALOG_LIMIT] says, to learn the current position of each channel.

For exact [CHAT_IDS] entries, the backup ignores the following settings.

- [CHAT_TYPES]
- include and exclude lists (they still reserve ids during correction)
- every folder variable

These settings still apply:

- [PRIORITY_CHAT_IDS]
- [SKIP_MEDIA_CHAT_IDS]
- supergroups adopted through [FOLLOW_CHAT_MIGRATIONS], minus any chat in [GLOBAL_EXCLUDE_CHAT_IDS], [GROUPS_EXCLUDE_CHAT_IDS] or [CHANNELS_EXCLUDE_CHAT_IDS]

Whitelist mode ignores the exclude lists, so `EXCLUDE_DELETE_EXISTING` does nothing here. The other delete options still apply: `SKIP_MEDIA_DELETE_EXISTING` and `YOUTUBE_VIDEOS_DELETE_EXISTING` delete on whitelisted chats too.

When an id is not found as written, the backup first looks for the other forms of the number in the account's session. A chat found there needs no dialog scan, so [WHITELIST_RESOLVE_DIALOG_LIMIT] does not apply to it.

Telegram sometimes cannot resolve an id the session has not seen yet. This is usually a private chat the account has not opened since logging in. The backup then scans up to [WHITELIST_RESOLVE_DIALOG_LIMIT] dialogs once to find it. The default is 1000, and 0 turns the scan off. The scan stops after 300 seconds whatever the limit.

The backup remembers ids that still fail after a full scan, so it does not repeat the scan on every run. Raising the limit clears that memory and allows a new scan. The warning about missing ids advises a higher limit only when the scan stopped at the limit. An interrupted scan does not put new ids on that list.

The backup looks for each [CHAT_IDS] entry. When only one other form of the number matches, it can use it unless a different form of the number appears in [CHAT_IDS], in an include or exclude list, or among followed migrations. An exact [CHAT_IDS] match still wins over an exclusion. [PRIORITY_CHAT_IDS] and [SKIP_MEDIA_CHAT_IDS] do not prevent a correction. The log gives a count for corrections during discovery. On every run, it reports missing entries that share a number with another configured chat separately from other misses, using counts only.

### Type-based mode

Type-based mode applies when [CHAT_IDS] is empty. The backup lists your regular and archived dialogs and checks each chat against these rules, in this order. The first rule that gives an answer wins.

1. A chat in [GLOBAL_EXCLUDE_CHAT_IDS] is skipped.
2. A chat in the exclude list for its type is skipped. The lists are [PRIVATE_EXCLUDE_CHAT_IDS], [GROUPS_EXCLUDE_CHAT_IDS] and [CHANNELS_EXCLUDE_CHAT_IDS].
3. If [GLOBAL_INCLUDE_CHAT_IDS] or [GLOBAL_INCLUDE_FOLDER_IDS] is set, a chat is captured only when it is in one of them. [CHAT_TYPES] and the per-type include lists are ignored. Unlike 9.15.1, this rule also applies to archived dialogs and chats fetched directly by id.
4. If the include list for the chat's type is set, only the chats in that list are captured for that type. This holds even when the type is missing from [CHAT_TYPES]. The per-type lists are [PRIVATE_INCLUDE_CHAT_IDS], [GROUPS_INCLUDE_CHAT_IDS] and [CHANNELS_INCLUDE_CHAT_IDS], plus the matching folder variables.
5. Otherwise [CHAT_TYPES] decides.

!!! warning "An include list narrows capture"
    Setting `GROUPS_INCLUDE_CHAT_IDS` to one group means that group is the only group captured.

These exclusions also stop [live updates](listener.md) and automatic gap filling for stored chats, but `fill-gaps -c <id>` still checks the chat you name and prints a warning.

## Recipes

Each recipe is a set of lines for your `.env` file. The ids are examples. Replace them with your own.

### Private chats and groups, no channels

```dotenv
CHAT_TYPES=private,groups
```

### Everything except one group

```dotenv
GROUPS_EXCLUDE_CHAT_IDS=-1001234567890
```

`GLOBAL_EXCLUDE_CHAT_IDS` works too. It excludes a chat of any type.

### All groups plus one channel

```dotenv
CHAT_TYPES=groups
CHANNELS_INCLUDE_CHAT_IDS=-1009876543210
```

Use the channel include list here, not `GLOBAL_INCLUDE_CHAT_IDS`. A global include would capture only that channel and drop every group.

### Only three chats

```dotenv
CHAT_IDS=-1001234567890,-123456789,123456789
```

This is whitelist mode. `GLOBAL_INCLUDE_CHAT_IDS` with the same three ids gives a similar result in type-based mode, with these differences:

- The backup still lists your dialogs.
- Exclude lists still apply.
- Folder variables still apply.
- [EXCLUDE_DELETE_EXISTING] still works.

### Add bots to the default types

```dotenv
CHAT_TYPES=private,groups,channels,bots
```

### Only the chats in one Telegram folder

```dotenv
GLOBAL_INCLUDE_FOLDER_IDS=3
```

See [Telegram folders](#telegram-folders) for how to find the folder id.

## Chat ids

Every id list takes the id with its type prefix, the same form the archive stores. Groups get a `-` and supergroups and channels get `-100`:

| Chat | Form | Example |
|------|------|---------|
| Supergroup or channel | `-100` followed by the id | `-1001234567890` |
| Basic group | `-` followed by the id | `-123456789` |
| User or bot | the id as it is | `123456789` |

To find an id, run one backup first. Then use any of these:

- The `list-chats` command prints every archived chat with its id.

    === "Docker"

        ```bash
        docker compose exec telegram-backup python -m telegram_archive list-chats
        ```

    === "pip"

        ```bash
        telegram-archive list-chats
        ```

- The viewer's chat list shows `ID:` on each chat.
- The chat info panel in the viewer shows the id as **Telegram ID**.

The backup first looks for a unique archived match for each missing id. For example, if only group `-7` exists, `GLOBAL_INCLUDE_CHAT_IDS=7` with `SKIP_MEDIA_CHAT_IDS=-7` backs up the group without downloading its media. Unlike 9.15.1, the backup checks the other lists for this account before changing an id.

| Where you wrote the id | When the backup corrects it | What happens if it cannot |
| --- | --- | --- |
| `CHAT_IDS` or any include list | No different form of the number appears in `CHAT_IDS` or any include or exclude list. | Each run warns how many requested chats it could not find. They are not backed up. Enter their full ids. |
| Any exclude list | No different form appears in `CHAT_IDS`, any include list or this same exclude list. Other exclude lists, media skips and priority settings do not block it. The id as written stays excluded too. | A warning counts conflicts that can leave chats eligible for backup. |
| `SKIP_MEDIA_CHAT_IDS` or `PRIORITY_CHAT_IDS` | No different form appears in any of the account’s chat id lists. | A warning counts conflicting entries. The matching chat may still download media or miss priority. |
| Deleting stored data | Never. Only the exact id in the applicable exclude or media skip list can authorize deletion. | A warning counts the chats whose data was kept when deletion was enabled. |

Repeating the same id in several lists still allows correction. The log gives counts without listing ids. When a global include list overrides per-type includes, the log counts the ignored ids. After looking up the active include lists, every backup, including scheduled runs, warns how many entries still match no chat. Those chats are not backed up. Enter the full id shown in the archive (`-100...` for a channel or supergroup, `-...` for a basic group).

!!! danger "A typo in an id list stops startup"
    Every id list must contain whole numbers separated by commas. A single entry that is not an integer stops startup. In 10.0, the error names the variable (`error: <VAR>: expected an integer.`). In 9.x, Python stops with a generic `invalid literal for int()` error that does not name the variable, so check every id list when you see it.

## Archived chats

Chats in Telegram's archive folder go through the same filter as every other chat. They are captured and marked as archived in the viewer.

The backup fetches an include-list id directly when it is missing from the dialog list. It does not do this for folder members. A chat admitted only through a folder must appear in your regular or archived dialog list.

## Telegram folders

The folder variables admit the chats of a Telegram folder:

| Variable | Admits |
|----------|--------|
| [GLOBAL_INCLUDE_FOLDER_IDS] | Chats of any type |
| [PRIVATE_INCLUDE_FOLDER_IDS] | Private chats and bots |
| [GROUPS_INCLUDE_FOLDER_IDS] | Groups |
| [CHANNELS_INCLUDE_FOLDER_IDS] | Channels |

They follow the same decision order as the matching id lists. [INCLUDE_FOLDER_IDS] is a deprecated alias of `GLOBAL_INCLUDE_FOLDER_IDS`.

Only chats listed explicitly in the folder count. A folder's category toggles, such as "all contacts" or "all groups", do not add chats here.

The backup reads folder membership again at the start of every run. If that read fails, it keeps the last membership it read. Folder variables are ignored in whitelist mode.

To find folder ids, run one backup, then query the archive database with any SQLite or PostgreSQL client:

```sql
SELECT account_id, id, title FROM chat_folders;
```

Folder ids are numbered per Telegram account. Two accounts can both have a folder 3 that holds different chats. With several accounts, scope folder variables per account as described in [Multiple accounts](multiple-accounts.md).

![Viewer chat list with folder tabs above the chats](../images/screenshots/chat-list-desktop.png)

The viewer shows the stored folders as tabs above the chat list.

## Priority, topics and media

[PRIORITY_CHAT_IDS] lists chats the backup processes first. Every other chat follows, most recently active first.

[SKIP_TOPIC_IDS] skips single topics of a forum group. Each entry is `chat_id:topic_id`, and entries are separated by commas:

```dotenv
SKIP_TOPIC_IDS=-1001234567890:1,-1001234567890:42
```

Topic 1 is the General topic. The backup does not store messages in a skipped topic. It still moves its sync position past them. Removing the topic from the list later does not fetch those messages. A malformed entry stops startup, and the error names the entry.

[SKIP_MEDIA_CHAT_IDS] keeps a chat's messages but skips its media. See [Media downloads](media.md).

## Changing filters later

Filters are read when the process starts. After you change them, restart the backup container or process, and the next run applies them.

A chat that becomes included gets its whole history on the next run.

A chat that becomes excluded keeps what the archive already holds. To delete it, set:

```dotenv
EXCLUDE_DELETE_EXISTING=true
```

Only an exact chat id in this account's global or matching per-type exclude list can delete data. A corrected exclusion covers both the id you wrote and its archived match. The backup skips the match, keeps its data and warns once per run. Unlike 9.15.1, an unmatched exclude entry stays separate from a different form of the same number in [CHAT_IDS] or any include list. The other chat can still be backed up. A warning gives the count, even when deletion is off. To delete it, enter the full id shown in the archive (`-100...` for a channel or supergroup, `-...` for a basic group).

If an exactly excluded chat appears in that run's dialog lists, the backup deletes:

- its messages, message versions, reactions and reaction history
- its media rows and their transcripts
- its sync position, forum topics and folder memberships
- the chat itself
- the `media/<chat_id>` folder and the chat's avatars
- push notification subscriptions scoped to that chat, when no other account still holds it

Files in `media/_shared` stay on disk. The backup does not delete chats that an include list or `CHAT_TYPES` leaves out. The option does nothing in whitelist mode.

!!! danger "Deletion cannot be undone"
    `EXCLUDE_DELETE_EXISTING=true` removes data on every run. Take a copy of the archive first, as described in [Backing up the archive](../operations/backup-and-restore.md).

## Group to supergroup migrations

Telegram can upgrade a basic group to a supergroup. The supergroup gets a new id. If that new id is outside your filters, the backup logs a warning with a count on every run.

To follow such chats, set:

```dotenv
FOLLOW_CHAT_MIGRATIONS=true
```

The backup then adopts the new id, captures it in the same run and keeps it in scope from then on, in both modes. Exclude lists still win.

## Deprecated names

| Old name | Current name |
|----------|--------------|
| [INCLUDE_CHAT_IDS] | [GLOBAL_INCLUDE_CHAT_IDS] |
| [EXCLUDE_CHAT_IDS] | [GLOBAL_EXCLUDE_CHAT_IDS] |
| [INCLUDE_FOLDER_IDS] | [GLOBAL_INCLUDE_FOLDER_IDS] |

The old name is read only when the current one is unset or empty.

Per-account filters are covered in [Multiple accounts](multiple-accounts.md).
