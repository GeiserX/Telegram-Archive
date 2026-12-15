<!-- SPDX-License-Identifier: GPL-3.0-or-later -->

# Rendered viewer parity

Run from the repository root with Python 3.14, the [viewer driver](../viewer/README.md) dependencies, Pillow with WebP, and ffmpeg on PATH. Use a trusted local viewer built with the `ta-viewer` feature `parity-clock`. Its login cookie expiry must honor the driver's fixed epoch. A regular build can fail during login before the media checks run.

Supply only closed, checkpointed synthetic demos generated with ffmpeg. Each argument is the parent of `backups/` containing the demo marker, SQLite database and real media. Repeat `--demo` to test each generator's output independently.

```sh
python -m rust.parity.rendered --self-check --demo reference-demo --demo rust-demo
python -m rust.parity.rendered --binary /absolute/path/to/telegram-archive-viewer --demo reference-demo --demo rust-demo
python -m rust.parity.rendered.planted --demo reference-demo
```

The driver copies the demo before opening SQLite, moves the seating-plan PNG deeper under `imports/book club/` in that copy and updates its media row. Both viewers get separate copies of that same input. This keeps each demo's random refs, dates and generated file bytes intact. Each side gets private storage, login cookies and an empty thumbnail cache. Only the local HTTP harness contacts either viewer.

Each demo runs 25 checks. A setup error or any difference exits nonzero. The self-check compares independent Python processes. The planted run changes the second Python client's actual HTTP replies in memory and expects exactly 13 failing cases with the intended diagnostics. It changes decoded pixels, original and partial responses, error details, nested files, HTML and CSS, and rewrites ZIPs with valid CRCs.

## Comparison rules

- Use the viewer driver's login and header comparisons, including session labels and its exclusions for Date, Server, Connection and Transfer-Encoding. Verify inline, forced download and range bytes against the source files. Require the expected 404 details for filtered, oversize, pending and missing-on-disk rows.
- Decode generated WebPs, require one frame and the expected dimensions, and compare encoded bytes exactly. Pixel error measurements explain failures and have no tolerance. Each Content-Length must match the bytes. Each generated file has its own write time and ETag. Check the time within the request at HTTP precision, validate the quoted tag format, require identical headers and bytes on the 200-size alias, and reuse the tag for an empty 304 on the 400-size alias. Compare remaining headers across peers. Original-file validators stay exact.
- Read every ZIP member to EOF with CRC verification. Compare ordered paths, regular-file mode 0644, compression method and uncompressed contents. ZIP writer details such as compressed streams, offsets and UTF-8 flags on ASCII paths can differ. Require each ZIP timestamp to fall within its request at two-second resolution. Validate the single UTC generation timestamp in the index at one-second resolution and replace only its digits and separators. Retain the application version, message dates, links, skip counts and all other HTML and CSS bytes.
- Verify the complete attachment inventory against the demo and its page links. Exercise text-only, links-only, missing storage, voice and stickers, cached posters and fresh-process poster generation. A warm poster must equal that side's video thumbnail. Both cold and warm posters undergo the same strict WebP comparison.

This covers the generated SQLite demos and their single-page exports. It does not exercise PostgreSQL, large or paginated ZIPs, browser playback or external integrations.
