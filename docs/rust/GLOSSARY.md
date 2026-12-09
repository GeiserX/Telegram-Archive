# Glossary

| Python term | Meaning | Rust name |
| --- | --- | --- |
| account | one archived Telegram identity | `Account` row, `account_id` |
| chat ref | opaque URL-safe chat identifier | `ChatContext::reference` |
| scope | DISPLAY_CHAT_IDS + account/ref entitlements | `ChatScope` |
| master | env-configured viewer with admin rights | `UserContext::master` |
| viewer | DB-backed restricted principal | `UserContext { role: "viewer" }` |
| share token | time-bound token granting chat access | `viewer_tokens`, role `token` |
| media key | `{message_id}_{type}` URL segment | `media_key` |
| earlier media | media replaced by an edit, `v{n}` | `media_versions` |
| transcript | speech-to-text row for a media file | `media_transcripts` |
| sync status | per-chat backup cursor | `sync_status` |
| full pass | rotating re-read for deletions/edits | `full_sync_cursor` |
