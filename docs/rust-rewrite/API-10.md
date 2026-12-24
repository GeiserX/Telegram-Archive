<!-- SPDX-License-Identifier: GPL-3.0-or-later -->

# API timestamps, booleans and ids in v10

v10 sends every timestamp in the viewer's JSON API in one form, in UTC, and every boolean as a JSON `true` or `false`. In 9.14.2 most timestamps had no offset, a few had `Z` or `+00:00`, one was in the backup's local time, and about twenty flags were `0` or `1`. A client had to guess which was which. 9.14.2 also sent the chat's `avatar_photo_id`, a 64-bit Telegram id, as a JSON number, which a browser rounds. v10 sends it as a string of digits.

This is the only intended difference between the 9.14.2 and v10 API payloads. The parity harness names it `v10-api-types` and checks it field by field with `rust/parity/viewer/v10_shapes.py`. Every field the table below does not list keeps its 9.14.2 type and value.

## The rules

**Timestamps.** Every timestamp has the form `YYYY-MM-DDTHH:MM:SS[.ffffff]Z`:

- It is UTC and always ends in `Z`.
- The fraction has exactly six digits. It is left out when the microseconds are zero, as before.
- A 9.14.2 value with no offset was already UTC, so v10 adds the `Z` and the instant stays the same.
- A 9.14.2 value with `+00:00` now ends in `Z`. A value with another offset is converted to UTC.
- `active_since` and `listener_active_since` were the backup's local time with no offset. v10 converts them to UTC.

| 9.14.2 | v10 |
|---|---|
| `2026-09-28T00:00:05` | `2026-09-28T00:00:05Z` |
| `2026-09-28T09:41:12.503118+00:00` | `2026-09-28T09:41:12.503118Z` |
| `2026-09-28T03:00:12Z` | `2026-09-28T03:00:12Z` |
| `2026-09-27T20:04:40` (backup in `Europe/Madrid`) | `2026-09-27T18:04:40Z` |

We use `Z` and not `+00:00` so a timestamp can go back into a query string as it is. A raw `+` in a URL reads as a space, which already broke `changed_since` in 9.x. The cursor parameters `before_date` (messages) and `before` (changes) take the `date` and `next_before` values a client received.

**Booleans.** Every field the table marks `boolean` is `true` or `false`. A field that was `0` or `1` becomes `false` or `true`. A field that was already a boolean is listed too, so the harness checks it stays one.

**Ids.** A field the table marks `id-string` is a 64-bit Telegram id. v10 sends it as a string of decimal digits, with a leading `-` for a negative id: `5123456789012345678` becomes `"5123456789012345678"`. Above 2^53, JavaScript's `JSON.parse` rounds a number, so a client read the wrong id. A custom emoji's `document_id` has been a string since 9.3.0 for the same reason.

**Nulls and missing fields.** A null stays null, and a field that 9.14.2 left out stays out. On message routes, `edit_hide` stays an integer (`0`, `1`, or null) to keep compatibility with iOS v0.2.6.

## What does not change

- `raw_data` and everything inside it, such as `raw_data.geo_live.at` and `raw_data.poll.closed`. It is stored Telegram data and keeps the shape the archive stored.
- `GET /api/chats/{chat_ref}/export`, in both formats. The JSON file shares its format with the `export` command, and people merge files from several runs, so its fields stay as in 9.14.2.
- Calendar dates such as `dates` from `/messages/dates`, and parameters a route echoes back.
- Counts and ids that look like flags: `version_count`, `use_count`, `reaction_history_omitted`, `deletions_blocked`, `count`.
- Request bodies. The routes still accept `0` and `1` for booleans, and timestamps with or without an offset, as 9.14.2 did.
- Error bodies (`{"detail": ...}`) and every non-JSON response.

## Every field that changes or is checked

The fourth column is the field's kind in v10. The last column is what 9.14.2 sent. `[]` means every item of a list. `{}` means every value of an object keyed by an id. A row whose last column says `boolean`, or a timestamp row already in v10 form, changes nothing for a client.

| Method | Route | Field | v10 kind | 9.14.2 |
|---|---|---|---|---|
| `GET` | `/api/auth/check` | `authenticated` | boolean | boolean |
| `GET` | `/api/auth/check` | `auth_required` | boolean | boolean |
| `GET` | `/api/auth/check` | `no_download` | boolean | boolean |
| `GET` | `/api/auth/check` | `proxy_auth` | boolean | boolean |
| `GET` | `/api/auth/check` | `setup_required` | boolean | boolean |
| `GET` | `/api/auth/check` | `oidc_enabled` | boolean | boolean |
| `POST` | `/api/login` | `success` | boolean | boolean |
| `POST` | `/api/logout` | `success` | boolean | boolean |
| `POST` | `/auth/token` | `success` | boolean | boolean |
| `POST` | `/auth/token` | `no_download` | boolean | boolean |
| `GET` | `/api/stats` | `stats_calculated_at` | utc-time | no offset |
| `GET` | `/api/stats` | `last_backup_time` | utc-time | `Z` |
| `GET` | `/api/stats` | `listener_active_since` | local-time | backup local time, no offset |
| `GET` | `/api/stats` | `show_stats` | boolean | boolean |
| `GET` | `/api/stats` | `listener_active` | boolean | boolean |
| `GET` | `/api/stats` | `backup_in_progress` | boolean | boolean |
| `GET` | `/api/stats` | `push_enabled` | boolean | boolean |
| `GET` | `/api/stats` | `enable_notifications` | boolean | boolean |
| `GET` | `/api/status` | `backup.last_run` | utc-time | `Z` |
| `GET` | `/api/status` | `stats_calculated_at` | utc-time | no offset |
| `GET` | `/api/status` | `backup.in_progress` | boolean | boolean |
| `GET` | `/api/status` | `listeners[].active` | boolean | boolean |
| `GET` | `/api/status` | `listeners[].active_since` | local-time | backup local time, no offset |
| `GET` | `/api/status` | `listeners[].last_update_at` | utc-time | `+00:00` |
| `GET` | `/api/status` | `listeners[].last_rate_limit_at` | utc-time | `+00:00` |
| `GET` | `/api/chats` | `chats[].account_deleted_at` | utc-time | no offset |
| `GET` | `/api/chats` | `chats[].created_at` | utc-time | no offset |
| `GET` | `/api/chats` | `chats[].updated_at` | utc-time | no offset |
| `GET` | `/api/chats` | `chats[].last_message_date` | utc-time | no offset |
| `GET` | `/api/chats` | `chats[].is_forum` | boolean | `0` or `1` |
| `GET` | `/api/chats` | `chats[].is_archived` | boolean | `0` or `1` |
| `GET` | `/api/chats` | `chats[].avatar_photo_id` | id-string | JSON number |
| `GET` | `/api/chats` | `chats[].preview.date` | utc-time | no offset |
| `GET` | `/api/chats` | `chats[].preview.outgoing` | boolean | boolean |
| `GET` | `/api/chats` | `has_more` | boolean | boolean |
| `GET` | `/api/chats/{chat_ref}` | `account_deleted_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}` | `created_at` | utc-time | not sent |
| `GET` | `/api/chats/{chat_ref}` | `updated_at` | utc-time | not sent |
| `GET` | `/api/chats/{chat_ref}` | `last_message_date` | utc-time | not sent |
| `GET` | `/api/chats/{chat_ref}` | `is_forum` | boolean | `0` or `1` |
| `GET` | `/api/chats/{chat_ref}` | `is_archived` | boolean | `0` or `1` |
| `GET` | `/api/chats/{chat_ref}` | `avatar_photo_id` | id-string | JSON number |
| `GET` | `/api/chats/{chat_ref}/messages` | `[].date` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages` | `[].edit_date` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages` | `[].created_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages` | `[].deleted_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages` | `[].sender_account_deleted_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages` | `[].is_outgoing` | boolean | `0` or `1` |
| `GET` | `/api/chats/{chat_ref}/messages` | `[].is_pinned` | boolean | `0` or `1` |
| `GET` | `/api/chats/{chat_ref}/messages` | `[].is_deleted` | boolean | `0` or `1` |
| `GET` | `/api/chats/{chat_ref}/messages` | `[].text_may_be_truncated` | boolean | not sent |
| `GET` | `/api/chats/{chat_ref}/messages` | `[].media.downloaded` | boolean | boolean |
| `GET` | `/api/chats/{chat_ref}/messages` | `[].media.no_download` | boolean | boolean |
| `GET` | `/api/chats/{chat_ref}/messages` | `[].media.transcripts[].requested_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages` | `[].media.transcripts[].completed_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages` | `[].media.transcript.requested_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages` | `[].media.transcript.completed_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages` | `[].removed_reactions[].removed_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages` | `[].removed_reactions[].back_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages` | `[].reaction_history[].observed_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages` | `[].snapshots.poll.observed_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages` | `[].snapshots.poll.differs_from_first` | boolean | boolean |
| `GET` | `/api/chats/{chat_ref}/messages` | `[].snapshots.preview.observed_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages` | `[].snapshots.preview.differs_from_first` | boolean | boolean |
| `GET` | `/api/chats/{chat_ref}/pinned` | `[].date` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/pinned` | `[].edit_date` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/pinned` | `[].created_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/pinned` | `[].deleted_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/pinned` | `[].sender_account_deleted_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/pinned` | `[].is_outgoing` | boolean | `0` or `1` |
| `GET` | `/api/chats/{chat_ref}/pinned` | `[].is_pinned` | boolean | `0` or `1` |
| `GET` | `/api/chats/{chat_ref}/pinned` | `[].is_deleted` | boolean | `0` or `1` |
| `GET` | `/api/chats/{chat_ref}/pinned` | `[].text_may_be_truncated` | boolean | not sent |
| `GET` | `/api/chats/{chat_ref}/pinned` | `[].media.downloaded` | boolean | boolean |
| `GET` | `/api/chats/{chat_ref}/pinned` | `[].media.no_download` | boolean | boolean |
| `GET` | `/api/chats/{chat_ref}/pinned` | `[].media.transcripts[].requested_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/pinned` | `[].media.transcripts[].completed_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/pinned` | `[].media.transcript.requested_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/pinned` | `[].media.transcript.completed_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/pinned` | `[].removed_reactions[].removed_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/pinned` | `[].removed_reactions[].back_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/pinned` | `[].reaction_history[].observed_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/pinned` | `[].snapshots.poll.observed_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/pinned` | `[].snapshots.poll.differs_from_first` | boolean | boolean |
| `GET` | `/api/chats/{chat_ref}/pinned` | `[].snapshots.preview.observed_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/pinned` | `[].snapshots.preview.differs_from_first` | boolean | boolean |
| `GET` | `/api/chats/{chat_ref}/messages/by-date` | `date` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages/by-date` | `edit_date` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages/by-date` | `created_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages/by-date` | `deleted_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages/by-date` | `sender_account_deleted_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages/by-date` | `is_outgoing` | boolean | `0` or `1` |
| `GET` | `/api/chats/{chat_ref}/messages/by-date` | `is_pinned` | boolean | `0` or `1` |
| `GET` | `/api/chats/{chat_ref}/messages/by-date` | `is_deleted` | boolean | `0` or `1` |
| `GET` | `/api/chats/{chat_ref}/messages/by-date` | `text_may_be_truncated` | boolean | not sent |
| `GET` | `/api/chats/{chat_ref}/messages/by-date` | `media.downloaded` | boolean | boolean |
| `GET` | `/api/chats/{chat_ref}/messages/by-date` | `media.no_download` | boolean | boolean |
| `GET` | `/api/chats/{chat_ref}/messages/by-date` | `media.transcripts[].requested_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages/by-date` | `media.transcripts[].completed_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages/by-date` | `media.transcript.requested_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages/by-date` | `media.transcript.completed_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages/by-date` | `removed_reactions[].removed_at` | utc-time | not sent |
| `GET` | `/api/chats/{chat_ref}/messages/by-date` | `removed_reactions[].back_at` | utc-time | not sent |
| `GET` | `/api/chats/{chat_ref}/messages/by-date` | `reaction_history[].observed_at` | utc-time | not sent |
| `GET` | `/api/chats/{chat_ref}/messages/by-date` | `snapshots.poll.observed_at` | utc-time | not sent |
| `GET` | `/api/chats/{chat_ref}/messages/by-date` | `snapshots.poll.differs_from_first` | boolean | not sent |
| `GET` | `/api/chats/{chat_ref}/messages/by-date` | `snapshots.preview.observed_at` | utc-time | not sent |
| `GET` | `/api/chats/{chat_ref}/messages/by-date` | `snapshots.preview.differs_from_first` | boolean | not sent |
| `GET` | `/api/chats/{chat_ref}/messages/{message_id}/versions` | `[].date` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages/{message_id}/versions` | `[].captured_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages/{message_id}/versions` | `[].media_only` | boolean | boolean |
| `GET` | `/api/chats/{chat_ref}/messages/{message_id}/versions` | `[].media[].downloaded` | boolean | boolean |
| `GET` | `/api/chats/{chat_ref}/messages/{message_id}/versions` | `[].media[].no_download` | boolean | boolean |
| `GET` | `/api/chats/{chat_ref}/messages/{message_id}/versions` | `[].media[].first_seen` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages/{message_id}/versions` | `[].media[].date` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/messages/{message_id}/versions` | `[].media[].captured_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/topics` | `topics[].date` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/topics` | `topics[].last_message_date` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/topics` | `topics[].is_closed` | boolean | `0` or `1` |
| `GET` | `/api/chats/{chat_ref}/topics` | `topics[].is_pinned` | boolean | `0` or `1` |
| `GET` | `/api/chats/{chat_ref}/topics` | `topics[].is_hidden` | boolean | `0` or `1` |
| `GET` | `/api/chats/{chat_ref}/stats` | `first_message_date` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/stats` | `last_message_date` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/avatars` | `[].seen_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/avatars` | `[].available` | boolean | boolean |
| `GET` | `/api/chats/{chat_ref}/media` | `items[].message_date` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/media` | `items[].deleted_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/media` | `items[].is_deleted` | boolean | boolean |
| `GET` | `/api/chats/{chat_ref}/media` | `has_more` | boolean | boolean |
| `GET` | `/api/chats/{chat_ref}/media` | `items[].downloaded` | boolean | boolean |
| `GET` | `/api/chats/{chat_ref}/media` | `items[].no_download` | boolean | boolean |
| `GET` | `/api/chats/{chat_ref}/media` | `items[].transcripts[].requested_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/media` | `items[].transcripts[].completed_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/media` | `items[].transcript.requested_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/media` | `items[].transcript.completed_at` | utc-time | no offset |
| `GET` | `/api/search/messages` | `results[].date` | utc-time | no offset |
| `GET` | `/api/search/messages` | `results[].chat.account_deleted_at` | utc-time | no offset |
| `GET` | `/api/search/messages` | `results[].is_deleted` | boolean | boolean |
| `GET` | `/api/search/messages` | `results[].chat.is_forum` | boolean | boolean |
| `GET` | `/api/search/messages` | `has_more` | boolean | boolean |
| `GET` | `/api/search/messages` | `indexed` | boolean | boolean |
| `GET` | `/api/search/messages` | `total_capped` | boolean | boolean |
| `GET` | `/api/tags/{tag}` | `results[].date` | utc-time | no offset |
| `GET` | `/api/tags/{tag}` | `results[].is_outgoing` | boolean | `0` or `1` |
| `GET` | `/api/tags/{tag}` | `has_more` | boolean | boolean |
| `GET` | `/api/tags/{tag}` | `truncated` | boolean | boolean |
| `GET` | `/api/tags/{tag}` | `total_capped` | boolean | boolean or null |
| `GET` | `/api/changes` | `changes[].date` | utc-time | no offset |
| `GET` | `/api/changes` | `next_before` | utc-time | no offset |
| `GET` | `/api/custom-emoji` | `{}.text_color` | boolean | boolean |
| `GET` | `/api/custom-emoji` | `{}.ready` | boolean | boolean |
| `GET` | `/api/transcription/status` | `enabled` | boolean | boolean |
| `GET` | `/api/transcription/status` | `configured` | boolean | boolean |
| `GET` | `/api/media/{media_id}/transcripts` | `[].requested_at` | utc-time | no offset |
| `GET` | `/api/media/{media_id}/transcripts` | `[].completed_at` | utc-time | no offset |
| `GET` | `/api/media/{media_id}/transcripts` | `[].created_at` | utc-time | no offset |
| `GET` | `/api/media/{media_id}/transcripts` | `[].job_stored_at` | utc-time | no offset |
| `GET` | `/api/media/{media_id}/transcripts` | `[].diarize` | boolean | boolean or null |
| `POST` | `/api/media/{media_id}/transcripts` | `requested_at` | utc-time | no offset |
| `POST` | `/api/media/{media_id}/transcripts` | `completed_at` | utc-time | no offset |
| `POST` | `/api/media/{media_id}/transcripts` | `created_at` | utc-time | no offset |
| `POST` | `/api/media/{media_id}/transcripts` | `job_stored_at` | utc-time | no offset |
| `POST` | `/api/media/{media_id}/transcripts` | `diarize` | boolean | boolean or null |
| `GET` | `/api/chats/{chat_ref}/media/{media_key}/transcripts` | `[].requested_at` | utc-time | no offset |
| `GET` | `/api/chats/{chat_ref}/media/{media_key}/transcripts` | `[].completed_at` | utc-time | no offset |
| `POST` | `/api/chats/{chat_ref}/media/{media_key}/transcripts` | `requested_at` | utc-time | no offset |
| `POST` | `/api/chats/{chat_ref}/media/{media_key}/transcripts` | `completed_at` | utc-time | no offset |
| `POST` | `/media/open/{chat_ref}/{media_key}` | `ok` | boolean | boolean |
| `POST` | `/media/open-path/{chat_ref}/{media_key}` | `ok` | boolean | boolean |
| `GET` | `/api/push/config` | `enabled` | boolean | boolean |
| `GET` | `/api/notifications/settings` | `enabled` | boolean | boolean |
| `GET` | `/api/admin/viewers` | `viewers[].created_at` | utc-time | no offset |
| `GET` | `/api/admin/viewers` | `viewers[].updated_at` | utc-time | no offset |
| `GET` | `/api/admin/viewers` | `viewers[].is_active` | boolean | `0` or `1` |
| `GET` | `/api/admin/viewers` | `viewers[].no_download` | boolean | `0` or `1` |
| `POST` | `/api/admin/viewers` | `is_active` | boolean | `0` or `1` |
| `POST` | `/api/admin/viewers` | `no_download` | boolean | `0` or `1` |
| `PUT` | `/api/admin/viewers/{viewer_id}` | `is_active` | boolean | `0` or `1` |
| `DELETE` | `/api/admin/viewers/{viewer_id}` | `success` | boolean | boolean |
| `GET` | `/api/admin/chats` | `chats[].account_deleted_at` | utc-time | no offset |
| `GET` | `/api/admin/audit` | `logs[].created_at` | utc-time | no offset |
| `GET` | `/api/admin/tokens` | `tokens[].expires_at` | utc-time | no offset |
| `GET` | `/api/admin/tokens` | `tokens[].last_used_at` | utc-time | no offset |
| `GET` | `/api/admin/tokens` | `tokens[].created_at` | utc-time | no offset |
| `GET` | `/api/admin/tokens` | `tokens[].is_revoked` | boolean | `0` or `1` |
| `GET` | `/api/admin/tokens` | `tokens[].no_download` | boolean | `0` or `1` |
| `POST` | `/api/admin/tokens` | `expires_at` | utc-time | no offset |
| `POST` | `/api/admin/tokens` | `created_at` | utc-time | no offset |
| `POST` | `/api/admin/tokens` | `no_download` | boolean | `0` or `1` |
| `PUT` | `/api/admin/tokens/{token_id}` | `expires_at` | utc-time | no offset |
| `PUT` | `/api/admin/tokens/{token_id}` | `is_revoked` | boolean | `0` or `1` |
| `PUT` | `/api/admin/tokens/{token_id}` | `no_download` | boolean | `0` or `1` |
| `DELETE` | `/api/admin/tokens/{token_id}` | `success` | boolean | boolean |
| `POST` | `/api/admin/sessions/end-all` | `success` | boolean | boolean |
| `POST` | `/api/admin/sessions/end-all` | `current_session_ended` | boolean | boolean |
| `WS` | `/ws/updates new_message` | `message.date` | utc-time | `+00:00` |
| `WS` | `/ws/updates new_message` | `message.edit_date` | utc-time | `+00:00` |
| `WS` | `/ws/updates new_message` | `message.created_at` | utc-time | not sent |
| `WS` | `/ws/updates new_message` | `message.deleted_at` | utc-time | not sent |
| `WS` | `/ws/updates new_message` | `message.sender_account_deleted_at` | utc-time | not sent |
| `WS` | `/ws/updates new_message` | `message.is_outgoing` | boolean | `0` or `1` |
| `WS` | `/ws/updates new_message` | `message.is_pinned` | boolean | not sent |
| `WS` | `/ws/updates new_message` | `message.is_deleted` | boolean | not sent |
| `WS` | `/ws/updates new_message` | `message.text_may_be_truncated` | boolean | boolean |
| `WS` | `/ws/updates new_message` | `message.media.downloaded` | boolean | boolean |
| `WS` | `/ws/updates new_message` | `message.media.no_download` | boolean | boolean |
| `WS` | `/ws/updates new_message` | `message.media.transcripts[].requested_at` | utc-time | not sent |
| `WS` | `/ws/updates new_message` | `message.media.transcripts[].completed_at` | utc-time | not sent |
| `WS` | `/ws/updates new_message` | `message.media.transcript.requested_at` | utc-time | not sent |
| `WS` | `/ws/updates new_message` | `message.media.transcript.completed_at` | utc-time | not sent |
| `WS` | `/ws/updates new_message` | `message.removed_reactions[].removed_at` | utc-time | not sent |
| `WS` | `/ws/updates new_message` | `message.removed_reactions[].back_at` | utc-time | not sent |
| `WS` | `/ws/updates new_message` | `message.reaction_history[].observed_at` | utc-time | not sent |
| `WS` | `/ws/updates new_message` | `message.snapshots.poll.observed_at` | utc-time | not sent |
| `WS` | `/ws/updates new_message` | `message.snapshots.poll.differs_from_first` | boolean | not sent |
| `WS` | `/ws/updates new_message` | `message.snapshots.preview.observed_at` | utc-time | not sent |
| `WS` | `/ws/updates new_message` | `message.snapshots.preview.differs_from_first` | boolean | not sent |
| `WS` | `/ws/updates edit` | `edit_date` | utc-time | `+00:00` or null |
| `WS` | `/ws/updates edit` | `edit_hide` | boolean | `0` or `1` |
| `WS` | `/ws/updates edit` | `media.downloaded` | boolean | boolean |
| `WS` | `/ws/updates edit` | `media.no_download` | boolean | boolean |
| `WS` | `/ws/updates edit` | `media.transcripts[].requested_at` | utc-time | not sent |
| `WS` | `/ws/updates edit` | `media.transcripts[].completed_at` | utc-time | not sent |
| `WS` | `/ws/updates edit` | `media.transcript.requested_at` | utc-time | not sent |
| `WS` | `/ws/updates edit` | `media.transcript.completed_at` | utc-time | not sent |
| `WS` | `/ws/updates delete` | `deleted_at` | utc-time | no offset, or null after a hard delete |
| `WS` | `/ws/updates pin` | `pinned` | boolean | boolean |

The `new_message` frame's `message` has the fields of a message from the messages route, so its rows repeat them. In 9.14.2 the frame's `date` and `edit_date` carried `+00:00`, unlike the route. The `reaction` and `transcript` frames and the control frames (`pong`, `subscribed`, `subscribe_denied`, `unsubscribed`) have no timestamp or boolean.

The v10 viewer writes these forms itself. It does not pass through what the backup put in a notification, so a frame has the v10 form whichever way the event reached the viewer.

## What a client changes

These apply to the viewer's own page and to any other client of the API, such as the iOS app.

1. **Parse timestamps as RFC 3339 with an optional fraction.** A parser that requires a fraction, or forbids one, fails on half the values. Apple's `ISO8601DateFormatter` needs two passes, one with `.withFractionalSeconds` and one without. JavaScript's `Date.parse` and moment's `moment.utc` read both forms.
2. **Stop adding a `Z` or an offset yourself.** Code that appends `Z` to a value with no offset produces `...ZZ` on v10 and fails to parse. Code that reads a value with no offset as local time gets the right time now.
3. **Decode the flags as booleans.** `is_outgoing`, `is_pinned`, `is_deleted`, `is_forum`, `is_archived`, the topic flags, `is_active`, `is_revoked` and `no_download` change type. A check like `msg.is_outgoing === 1` is false for every v10 message. Swift's `Codable` fails to decode `0` into a `Bool` and `true` into an `Int`. On message routes, `edit_hide` stays an integer (`0`, `1`, or null) for iOS v0.2.6 compatibility.
4. **Send cursors back as you got them, URL-encoded.** Pass a message's `date` as `before_date` and `next_before` as `before`. Encoding them stays correct for any value.
5. **Accept both forms during the move.** A rollback to 9.14.2 is supported, so a client that talks to both versions should accept a value with or without an offset and a flag as `0`/`1` or a boolean. It can stop accepting the 9.x forms after v11.
6. **Compare instants, not strings.** Text order is not time order, even within v10: because zero microseconds are omitted (`YYYY-MM-DDTHH:MM:SS[.ffffff]Z`), `2026-01-02T03:04:05.500000Z` sorts before `2026-01-02T03:04:05Z` as text although it is later. Parse timestamps to instants before comparing or sorting them.
7. **Read `avatar_photo_id` as a string.** It is a string of digits on v10 and a JSON number on 9.x. In JavaScript, keep it a string; `Number(...)` rounds it. A client that talks to both versions should accept both forms. The `photo_id` values in `/api/chats/{chat_ref}/avatars` stay JSON numbers on v10, or `null`.

Request bodies need no change. The routes accept the same input as before.
