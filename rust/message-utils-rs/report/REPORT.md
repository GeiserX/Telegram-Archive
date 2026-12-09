## `message-utils-rs` in Rust

![message-utils-rs report card](card.svg)

| | |
| --- | --- |
| Unit | `telegram_archive/message_utils.py` (Python) |
| Comparison | exact |
| Recorded cases matched | 209 / 209 |
| Speedup, call included | 3.8x (geometric mean) |
| Fallback to the original | 0.0% (0 of 209 recorded cases) |
| Switched on | off |
| End state | scaffold: delete the bindings at cut-over |

| Function | Cases | Original per call | Rust per call | Speedup |
| --- | ---: | ---: | ---: | ---: |
| `sanitize_media_filename` | 83 | 3.0 µs | 756 ns | 4.0x |
| `build_media_filename` | 126 | 5.5 µs | 1.5 µs | 3.7x |

### Kept in Python

| Export | Where | Reason |
| --- | --- | --- |
| `utcnow_naive` | `telegram_archive/message_utils.py:23` | takes nothing and reads the clock or randomness ('datetime.now'): one recorded case is one moment |
| `parse_utc_timestamp` | `telegram_archive/message_utils.py:28` | kept in Python for this hot-path unit port |
| `account_deleted` | `telegram_archive/message_utils.py:46` | kept in Python for this hot-path unit port |
| `sender_display_name` | `telegram_archive/message_utils.py:55` | kept in Python for this hot-path unit port |
| `resolve_sender_display_name` | `telegram_archive/message_utils.py:73` | kept in Python for this hot-path unit port |
| `compute_directory_size` | `telegram_archive/message_utils.py:95` | kept in Python for this hot-path unit port |
| `fallback_media_filename` | `telegram_archive/message_utils.py:240` | kept in Python for this hot-path unit port |
| `get_shared_file_path` | `telegram_archive/message_utils.py:277` | kept in Python for this hot-path unit port |
| `resolve_shared_file_path` | `telegram_archive/message_utils.py:290` | kept in Python for this hot-path unit port |
| `shared_link_target` | `telegram_archive/message_utils.py:318` | kept in Python for this hot-path unit port |
| `broken_shared_link_target` | `telegram_archive/message_utils.py:343` | kept in Python for this hot-path unit port |
| `place_copy` | `telegram_archive/message_utils.py:357` | returns nothing: the recording only compares return values, so a port that does nothing would pass |
| `deduplicate_shared_file` | `telegram_archive/message_utils.py:386` | async: calling it returns a coroutine, not its result |
| `compute_file_hash_cached` | `telegram_archive/message_utils.py:443` | kept in Python for this hot-path unit port |
| `compute_file_hash_async` | `telegram_archive/message_utils.py:465` | async: calling it returns a coroutine, not its result |
| `compute_file_hash` | `telegram_archive/message_utils.py:475` | kept in Python for this hot-path unit port |
| `finalize_atomic_download` | `telegram_archive/message_utils.py:487` | kept in Python for this hot-path unit port |
| `declared_document_size` | `telegram_archive/message_utils.py:537` | kept in Python for this hot-path unit port |
| `check_complete_download` | `telegram_archive/message_utils.py:564` | returns nothing: the recording only compares return values, so a port that does nothing would pass |
| `short_file_behind` | `telegram_archive/message_utils.py:580` | kept in Python for this hot-path unit port |
| `ensure_prefix_of` | `telegram_archive/message_utils.py:605` | returns nothing: the recording only compares return values, so a port that does nothing would pass |
| `replace_short_file` | `telegram_archive/message_utils.py:624` | returns nothing: the recording only compares return values, so a port that does nothing would pass |
| `kept_beside_name` | `telegram_archive/message_utils.py:645` | kept in Python for this hot-path unit port |
| `keep_beside` | `telegram_archive/message_utils.py:656` | returns nothing: the recording only compares return values, so a port that does nothing would pass |
| `replace_short_file_or_keep_beside` | `telegram_archive/message_utils.py:669` | kept in Python for this hot-path unit port |
| `download_and_shard_media` | `telegram_archive/message_utils.py:692` | calls its parameter 'download_coro': a callable |
| `classify_media_type` | `telegram_archive/message_utils.py:916` | kept in Python for this hot-path unit port |
| `extract_media_attributes` | `telegram_archive/message_utils.py:1009` | kept in Python for this hot-path unit port |
| `media_display_filename` | `telegram_archive/message_utils.py:1087` | kept in Python for this hot-path unit port |
| `extract_webpage_preview` | `telegram_archive/message_utils.py:1117` | kept in Python for this hot-path unit port |
| `extract_poll_results` | `telegram_archive/message_utils.py:1142` | kept in Python for this hot-path unit port |
| `extract_poll_state` | `telegram_archive/message_utils.py:1171` | kept in Python for this hot-path unit port |
| `extract_media_poll` | `telegram_archive/message_utils.py:1201` | kept in Python for this hot-path unit port |
| `is_youtube_url` | `telegram_archive/message_utils.py:1219` | kept in Python for this hot-path unit port |
| `is_youtube_preview_video` | `telegram_archive/message_utils.py:1241` | kept in Python for this hot-path unit port |
| `describe_exception` | `telegram_archive/message_utils.py:1267` | kept in Python for this hot-path unit port |
| `chat_title_for_log` | `telegram_archive/message_utils.py:1314` | kept in Python for this hot-path unit port |
| `chat_id_for_log` | `telegram_archive/message_utils.py:1345` | kept in Python for this hot-path unit port |
| `extract_topic_id` | `telegram_archive/message_utils.py:1360` | kept in Python for this hot-path unit port |
| `service_action_type` | `telegram_archive/message_utils.py:1386` | kept in Python for this hot-path unit port |
| `service_message_text` | `telegram_archive/message_utils.py:1408` | kept in Python for this hot-path unit port |
| `normalize_reaction_emoji` | `telegram_archive/message_utils.py:1475` | kept in Python for this hot-path unit port |
| `extract_reactions` | `telegram_archive/message_utils.py:1503` | kept in Python for this hot-path unit port |
| `normalize_configured_chat_ids` | `telegram_archive/message_utils.py:1546` | kept in Python for this hot-path unit port |
| `classify_extended_media` | `telegram_archive/message_utils.py:1615` | kept in Python for this hot-path unit port |
| `extract_extended_media_details` | `telegram_archive/message_utils.py:1622` | kept in Python for this hot-path unit port |
| `is_map_preview_name` | `telegram_archive/message_utils.py:1792` | kept in Python for this hot-path unit port |
| `payload_has_point` | `telegram_archive/message_utils.py:1804` | kept in Python for this hot-path unit port |
| `contact_payload_from_vcard` | `telegram_archive/message_utils.py:1819` | kept in Python for this hot-path unit port |
| `extract_media_payload` | `telegram_archive/message_utils.py:1883` | kept in Python for this hot-path unit port |
| `merge_geo_live` | `telegram_archive/message_utils.py:1930` | kept in Python for this hot-path unit port |
| `extract_forward_origin` | `telegram_archive/message_utils.py:1975` | kept in Python for this hot-path unit port |
| `message_plain_text` | `telegram_archive/message_utils.py:2009` | kept in Python for this hot-path unit port |
| `message_edit_hide` | `telegram_archive/message_utils.py:2034` | kept in Python for this hot-path unit port |
| `message_seen_at` | `telegram_archive/message_utils.py:2044` | kept in Python for this hot-path unit port |
| `media_read_date` | `telegram_archive/message_utils.py:2058` | kept in Python for this hot-path unit port |
| `custom_emoji_reaction_id` | `telegram_archive/message_utils.py:2095` | kept in Python for this hot-path unit port |
| `custom_emoji_ids_from_reactions` | `telegram_archive/message_utils.py:2101` | kept in Python for this hot-path unit port |
| `custom_emoji_ids_from_entities` | `telegram_archive/message_utils.py:2111` | kept in Python for this hot-path unit port |
| `custom_emoji_file_name` | `telegram_archive/message_utils.py:2131` | kept in Python for this hot-path unit port |
| `serialize_message_entities` | `telegram_archive/message_utils.py:2137` | kept in Python for this hot-path unit port |
| `message_entities` | `telegram_archive/message_utils.py:2181` | kept in Python for this hot-path unit port |
| `rich_message_of` | `telegram_archive/message_utils.py:2259` | kept in Python for this hot-path unit port |
| `render_rich_message` | `telegram_archive/message_utils.py:2489` | kept in Python for this hot-path unit port |
| `message_rich_payload` | `telegram_archive/message_utils.py:2502` | kept in Python for this hot-path unit port |
| `rich_message_payload` | `telegram_archive/message_utils.py:2508` | kept in Python for this hot-path unit port |
| `downloadable_media_payload` | `telegram_archive/message_utils.py:2542` | kept in Python for this hot-path unit port |
| `media_file_id` | `telegram_archive/message_utils.py:2557` | kept in Python for this hot-path unit port |
| `stored_media_file_id` | `telegram_archive/message_utils.py:2595` | kept in Python for this hot-path unit port |
| `media_download_allowed` | `telegram_archive/message_utils.py:2612` | kept in Python for this hot-path unit port |
| `ShortDownloadError` | `telegram_archive/message_utils.py:518` | class: inherits from Exception |
| `ShortFileMismatchError` | `telegram_archive/message_utils.py:528` | class: inherits from Exception |

Measured with `rust-anything report` on Intel(R) Xeon(R) CPU D-1581 @ 1.80GHz, 28 cores, Linux: `diff` replays every recorded case, `bench` times them on both sides as callers call them. Reproduce: `rust-anything diff` and `rust-anything bench` in the crate folder.
