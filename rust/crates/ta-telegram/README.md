# ta-telegram

Telegram Archive's account-scoped client for grammers 0.12. The caller provides a Tokio runtime with I/O and time enabled, interactive prompts, archive persistence and download paths. All archive reads use the ordinary account API. The crate does not use takeout.

## Account lifecycle

- Call `Account::authorize_new` for first login or explicit reauthorization. Choose a **new directory** under a trusted private parent each time. The caller supplies application configuration and a phone number. The asynchronous prompt receives `Prompt::Code` and, when needed, `Prompt::Password`. Hide input and return `None` to cancel. Each stage permits three attempts.
- The directory contains an exclusive lock marker and a private SQLite database. The app implements grammers 0.12’s `Session` interface with SQLx, sharing the SQLite driver used by `ta-db`. Keep the directory and both files private (0700 and 0600 on Unix). A failed or cancelled attempt can leave a private directory behind. Existing directories are never reused for a fresh login. Resume accepts only this app’s versioned store. Telethon and grammers’ built-in SQLite stores are unsupported. There is no import or migration. Reauthorization leaves older logins intact.
- Use `Account::resume` for unattended starts. It only opens a marked store, never requests a code, and verifies the full normalized phone against the current non-bot account. A mismatch fails closed. Only a newly created mismatched login gets a best-effort sign-out.
- Share one account between backup and listener. Drop the listener and await `Account::shutdown` before reopening the directory. Treat the database, raw TL objects, peer references and proxy configuration as private. Avoid logging raw replies or enabling verbose dependency tracing.

## Backup and listener contract

1. Walk `DialogCursor::first(Folder::Main)` and `Folder::Archived` separately with `backup.dialogs`. Follow each page's `next` and collect `channel_states()`. The pages cache peer information needed for channel catch-up. User-defined folders come from `dialog_filters`. Resolve cached peer references with `backup.peer`, using the actual account ID for saved messages.
2. Pass the collected states to `account.listen` once. Existing channel checkpoints take precedence. Process each `batch` including its user and chat tables. Use `classify` to route events. Peerless deletions apply only to the account-wide message namespace. Persist the whole batch before `ack`, including empty batches that advance state. Until acknowledged, the same batch is returned again. Use idempotent archive writes because a crash between writes and acknowledgment can replay events. Grammers uses a bounded incoming queue and difference recovery. Keep a periodic backup reconciliation pass.
3. `history` reads up to 100 messages in an exclusive ID interval. Commit oldest first and advance with `next_after`, including on pages containing only placeholders. A short page can have a continuation. `lookup` retains the full TL reply. Apply deletions only for `Observation::Deleted`. Omitted, duplicate, wrong-peer or misaligned results cannot establish deletion. `Unknown` leaves the local row untouched.
4. Use `topics` for paged forum metadata, `replies` for message threads and `rich_message` to expand partial content. Raw replies preserve associated entities. The crate also exposes contacts, username resolution, peer dialogs, descriptions, pinned messages, reaction snapshots and custom emoji documents.

## Retries and downloads

Reads retry the same request after transport interruptions and ordinary or premium flood waits. Defaults allow five retries, exponential delays from two to 300 seconds and server waits up to one hour. Each raw read attempt times out after 60 seconds. Use `with_retry(Retry::ONCE)` for optional work that must defer immediately. Login requests are never automatically replayed by this retry policy. Grammers reconnects on demand and catches up from saved update state. A stopped pool requires reopening the account. Lost authorization requires explicit login in a fresh directory.

Use `Download::document`, `Download::photo` or supply an input file location directly for thumbnails and profile photos. Pass an archive-controlled destination under a trusted directory. Downloads use sequential 512 KiB chunks, a byte cap and an optional exact size. A nonempty short final chunk or EOF determines completion when the size is unknown. Only a completed file is published, without replacing an existing path. `Exists` makes no claim about file integrity. Refresh expired references by fetching the source message again.

## Compatibility limits

- Phone code and optional two-step verification are supported. QR authorization, sign-up and paid login challenges are unsupported. Grammers 0.12 has an unimplemented paid-code response path.
- SOCKS5 with an explicit port is supported through the grammers proxy feature. MTProxy and a separate remote-DNS toggle are unavailable.
- File migration uses the requested data center. Grammers handles secondary authorization for ordinary media. Map pages expose the configured web-file data center and bounded geographic requests. A secondary data center that needs separate authorization for web files can return an authorization error.
- CDN support is disabled. Raw redirects return `Error::Cdn`. The grammers secondary authorization helper also disables CDN and assumes a redirect cannot occur. No CDN decryption or parallel transfer is implemented.
- Tests run entirely against synthetic TL bytes, an in-memory update channel, simulated prompts and temporary stores. They do not exercise live login, proxy routing or cross-data-center transfers.
