# ta-assets

Capture small profile photos, account-specific observations and shared custom
emoji. Requires the migrated archive schema. No account is opened here.
`DOWNLOAD_MEDIA`, `LISTEN_NEW_MESSAGES_MEDIA` and chat attachment exclusions
do not disable these assets. Avatar requests use an independent 8 MiB safety
limit. A zero photo ID on a concrete photo uses the `_current.jpg` fallback.
An empty photo has no target. History is ordered by `seen_at DESC, id DESC`.

## Capture and updates

Backup observes the avatar only after a dialog passes its filters. The
listener refreshes profile metadata on eligible service messages. Historical
photo payloads never replace the current picture. Filesystem and transport
failures leave message capture independent of the asset retry queue.

The shared emoji queue drains every five minutes while listening. A flood
response defers work. Listener shutdown cancels the timer with the update
stream. Draining after a backup and during explicit maintenance comes in a
later stage.
