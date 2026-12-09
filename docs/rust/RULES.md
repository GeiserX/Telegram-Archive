# Port rules

Behavior the port must keep exactly, learned from corrections. Every agent prompt rust-anything writes includes these rules. Edit them by hand, or add one with `rust-anything rules --add`.

- Python datetime values are naive UTC and serialize as YYYY-MM-DDTHH:MM:SS[.ffffff] without a Z suffix.
- All SQL uses portable ? placeholders bound through crate::db::Bind; PostgreSQL rewrites them to $n.
- Media filenames follow the gated sanitize_media_filename/build_media_filename behavior in rust/message-utils-rs.
