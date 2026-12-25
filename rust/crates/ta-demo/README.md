# Demo archive

Run `cargo run --bin generate-dummy-db -- --data-dir demo-data` to create
`demo-data/backups/telegram_backup.db` and its media. The destination
defaults to `demo-data`. Use a disposable directory. The generator builds the archive
in a sibling directory and closes SQLite before publishing it. With an
existing database, `--force` requires a regular marker with the exact demo
signature and replaces the entire `backups` directory, including unrelated
files there. Without a database, unrelated entries are preserved. A collision
with a generated media directory stops publication, including when the
directory contains the deliberately absent ferry clip.

The generator always opens a local SQLite file by path. It needs no
Telegram configuration, Python interpreter or network service. FFmpeg on
`PATH` enables five voice notes, a round video, a video clip, a silent
animation and a transparent WebM sticker. Without an encoder, the affected
messages stay in the archive with unavailable media and no transcript.
The missing ferry video is intentional in both modes.

## Maintaining parity

The JSON files contain the synthetic dialogue, participants, topic
definitions and sun drawing from the Python generator. The Rust script
selects filler and channel events, computes message keys and dates, and
builds the two account views. The two clock fixtures cover the change of
calendar anchor at 09:00 UTC.

The standalone schema in [fixtures/schema.sql](fixtures/schema.sql)
contains the DDL from a fresh Python SQLite archive at Alembic revision
044 and the four SQLite change-feed indexes added by 10.0. SQLite creates the FTS5 shadow tables itself. Replace `create_empty`
in [src/main.rs](src/main.rs) when integrating shared migrations. The
seeder takes an open connection and a UTC timestamp.

Run `cargo test` for the standalone checks. Run
`cargo test --test generator playable_media -- --ignored` with FFmpeg and
ffprobe to check all nine encoded files. This requires libopus, libx264,
AAC and libvpx-vp9.
