# telegram-archive

The binary uses the adjacent Rust crates for argument parsing, configuration,
storage and archive operations. Run `migrate` before capture, scheduling or
import. Stop archive writers before migration or merge.

- `auth` requests a code and optional two-step password using hidden prompts.
  Use `auth --qr` for device approval in a private terminal.
  Each configured session path must be a **new directory**. Use a fresh name
  after a failed authorization. Existing Telethon sessions cannot be resumed.
- `backup` (alias `run`) captures the configured accounts in order.
  `backfill-topics` resets the selected chat's cursors before a text sweep.
- `schedule` (alias `scheduler`) runs the initial sweep and cron timer.
  With listeners enabled, each listener shares its account with capture.
  A change in archived chat membership triggers a listener restart because
  the transport permits one receiver per connection. SIGINT and, on Unix,
  SIGTERM request shutdown.
- `check-health` checks the scheduler heartbeat using process settings
  `HEARTBEAT_FILE` and `HEARTBEAT_MAX_AGE_SECONDS` (default 180). It does
  not open the archive or load dotenv. Use `status --json` for backup
  freshness, listener activity, media counts and database size.
- `stats` reads cached statistics. `list-chats` lists archived chats.
  `check-media` inspects files and only attempts repairs with `--repair`.
- `import` accepts Desktop JSON exports and per-chat HTML exports. Supply
  `--chat-id` for HTML. When both formats are present, the importer uses
  `result.json`. Imports target the default archive account. `merge` copies from a stopped archive. Both support
  `--dry-run`.
- `export` and `export-chat` read archive snapshots. Use `fill-gaps` to
  revisit missing messages. Run `reclassify-round-videos` or `backfill-details`
  to repair existing metadata. Review each command's help before applying changes.
- The scheduler can also fill gaps, deliver live events and drain transcription
  jobs. The Python library worker shares the manual backup's media and
  reconciliation passes.

## Verification

Run `cargo test -p ta-cli` from the Rust workspace. From the repository root,
run the [command comparison](../../parity/commands/README.md) and the
[transfer checks](../../parity/transfer/README.md) against a freshly built
binary. The checks use disposable archives and synthetic data. They do not
exercise a live Telegram account.
