# Port map: telegram-archive

1 of 9 units have a Rust port; no original changed since it was recorded.

## Ports

| Unit | Crate | In Rust | Kept in the original | Cases | Last diff | Original | Last change |
| --- | --- | --- | --- | ---: | ---: | --- | --- |
| `telegram_archive/message_utils.py` | `rust/message-utils-rs` | `sanitize_media_filename`, `build_media_filename` | `utcnow_naive`, `parse_utc_timestamp`, `account_deleted`, `sender_display_name`, `resolve_sender_display_name`, `compute_directory_size`, `fallback_media_filename`, `get_shared_file_path`, `resolve_shared_file_path`, `shared_link_target`, `broken_shared_link_target`, `place_copy`, `deduplicate_shared_file`, `compute_file_hash_cached`, `compute_file_hash_async`, `compute_file_hash`, `finalize_atomic_download`, `declared_document_size`, `check_complete_download`, `short_file_behind`, `ensure_prefix_of`, `replace_short_file`, `kept_beside_name`, `keep_beside`, `replace_short_file_or_keep_beside`, `download_and_shard_media`, `classify_media_type`, `extract_media_attributes`, `media_display_filename`, `extract_webpage_preview`, `extract_poll_results`, `extract_poll_state`, `extract_media_poll`, `is_youtube_url`, `is_youtube_preview_video`, `describe_exception`, `chat_title_for_log`, `chat_id_for_log`, `extract_topic_id`, `service_action_type`, `service_message_text`, `normalize_reaction_emoji`, `extract_reactions`, `normalize_configured_chat_ids`, `classify_extended_media`, `extract_extended_media_details`, `is_map_preview_name`, `payload_has_point`, `contact_payload_from_vcard`, `extract_media_payload`, `merge_geo_live`, `extract_forward_origin`, `message_plain_text`, `message_edit_hide`, `message_seen_at`, `media_read_date`, `custom_emoji_reaction_id`, `custom_emoji_ids_from_reactions`, `custom_emoji_ids_from_entities`, `custom_emoji_file_name`, `serialize_message_entities`, `message_entities`, `rich_message_of`, `render_rich_message`, `message_rich_payload`, `rich_message_payload`, `downloadable_media_payload`, `media_file_id`, `stored_media_file_id`, `media_download_allowed`, `ShortDownloadError`, `ShortFileMismatchError` | 209 | 209/209 | unchanged | none |

## Not ported yet

In the order `analyze` suggests.

| Unit | Status | Lines | Exports | Readiness |
| --- | --- | ---: | ---: | ---: |
| `scripts/` | caution | 3414 | 55 | 0 |
| `telegram_archive/db/` | caution | 11169 | 48 | 0 |
| `telegram_archive/alembic/versions/` | caution | 3950 | 89 | 0 |
| `telegram_archive/transcription_providers/` | blocked | 303 | 8 | 69 |
| `telegram_archive/alembic/` | caution | 123 | 5 | 88 |
| `src/__init__.py` | blocked | 50 | 0 | 81 |
| `src/__main__.py` | ready | 5 | 0 | 100 |
| `telegram_archive/web/` | blocked | 6943 | 131 | 0 |

3 of these units have no port on purpose (3 blocked, 0 kept in the original), so 5 units are left to port:

- `telegram_archive/transcription_providers/`: blocked, Uses dynamic code (eval, code built at runtime or computed imports)
- `src/__init__.py`: blocked, Uses dynamic code (eval, code built at runtime or computed imports)
- `telegram_archive/web/`: blocked, `fastapi` has no Rust equivalent; `starlette` has no Rust equivalent

Regenerate with `rust-anything map --write`. Commit this file: when the original changes upstream, the next map marks every port whose recording it outdated.
