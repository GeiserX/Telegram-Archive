"""
Real-time event listener for Telegram message edits and deletions.
Catches events as they happen and updates the local database immediately.

Safety features:
- LISTEN_EDITS: Apply text edits (default: true, safe)
- LISTEN_DELETIONS: Delete messages (default: false, opt-in mirror mode)
- Mass operation detection: Blocks bulk deletions to protect data

Mass operation protection is rate limiting, not buffering, and covers
deletions only. An edit keeps the earlier text and its formatting as a
version, so edits are never limited. Deletions under
the threshold are applied immediately; disable LISTEN_DELETIONS to guarantee
Telegram deletions never remove archived messages.
"""

import asyncio
import json
import logging
import os
import time
import weakref
from collections import deque
from datetime import UTC, datetime, timedelta
from typing import Any, NamedTuple

from telethon import TelegramClient, events
from telethon.tl.types import (
    UpdateMessagePoll,
    UpdateMessageReactions,
    UpdatePinnedChannelMessages,
    UpdatePinnedMessages,
    User,
)
from telethon.utils import get_peer_id

from .avatar_utils import avatar_photo_id, get_avatar_paths
from .config import AccountConfig, Config, sync_deletions_edits_older_budget, sync_deletions_edits_window
from .custom_emoji import CUSTOM_EMOJI_BATCH, fetch_custom_emoji
from .db import DatabaseAdapter, create_adapter
from .db.cleaning import error_class, is_data_error, log_set_aside, safe_detail
from .db.models import account_metadata_key
from .event_webhook import EventWebhookSender
from .map_preview import fetch_map_preview
from .media_integrity import visible_media_root
from .message_utils import (
    MAP_PREVIEW_TYPES,
    METADATA_ONLY_MEDIA_TYPES,
    _photo_size_bytes,
    account_deleted,
    archived_sender,
    build_media_filename,
    check_complete_download,
    classify_media_type,
    compute_file_hash_async,
    declared_document_size,
    describe_exception,
    download_and_shard_media,
    downloadable_media_payload,
    extract_forward_origin,
    extract_media_attributes,
    extract_media_payload,
    extract_media_poll,
    extract_poll_state,
    extract_reactions,
    extract_topic_id,
    extract_webpage_preview,
    fallback_media_filename,
    finalize_atomic_download,
    is_map_preview_name,
    is_youtube_preview_video,
    media_download_allowed,
    media_file_id,
    media_read_date,
    message_edit_hide,
    message_entities,
    message_plain_text,
    message_rich_payload,
    message_seen_at,
    replace_short_file_or_keep_beside,
    sanitize_media_filename,
    service_action_type,
    service_message_text,
    short_file_behind,
    utcnow_naive,
)
from .realtime import NotificationType, RealtimeNotifier
from .session_lock import hold_session_lock_for
from .telegram_backup import (
    _cache_telegram_video_thumb,
    _pre_generate_thumbnail,
    absorb_media_floods,
    call_with_flood_retry,
    complete_rich_message,
)
from .transcription import transcribe_media
from .transcription_contract import is_transcribable
from .update_state import remember_saved_state, resume_saved_state
from .web.media_utils import resolve_stored_media_path

logger = logging.getLogger(__name__)

# The media fields an edit frame carries: the message API's nested media row.
# The viewer turns the storage id into the URL key and the URL (the id's
# ``_v{n}`` becomes the ``?v=`` cache key) and applies the login's download rule.
# ``downloaded`` lets it word a file the archive will download again.
_FRAME_MEDIA_KEYS = (
    "id",
    "type",
    "file_path",
    "file_name",
    "file_size",
    "mime_type",
    "width",
    "height",
    "duration",
    "downloaded",
)

# The UpdateMessagePoll lookup cache (TelegramListener._poll_messages): how
# many polls it holds, and how long a poll not found in the archive is not
# looked up again. Each lookup reads the whole messages table, and the polls
# not found are mostly in chats the archive does not keep, so a miss is kept
# for hours. A poll this listener stores replaces its miss at once; the
# backup's later reads and the sync compare the poll of every message they
# read, and a poll's closing arrives as an edit, which needs no lookup.
POLL_LOOKUP_CACHE_SIZE = 4096
POLL_LOOKUP_MISS_SECONDS = 6 * 60 * 60

# How often a running listener stamps listener_heartbeat. status.py counts a
# listener as running while the stamp is under three minutes old.
LISTENER_HEARTBEAT_SECONDS = 30

# How many media files the listener downloads at once. Telethon runs every
# update in its own task, and a catch-up after an outage replays the whole
# missed window at once: without a cap, every replayed photo or file would
# start its own transfer on the one shared client, run into FloodWaits together
# and hold the rate-limit pause for all of them. The message row is written
# before the wait, so only the file waits.
LISTENER_MEDIA_CONCURRENCY = 3

# How often a running listener fetches the files of custom emoji it noted
# (a reaction or text with one Telegram had not shown the archive before).
# One indexed read when nothing is new; otherwise one request for up to 100.
LISTENER_CUSTOM_EMOJI_SECONDS = 5 * 60


class MassOperationProtector:
    """
    Rate-limiting protection against mass deletions.

    Only deletions pass through it. Edits are never rate limited: an edit
    keeps the earlier text and its formatting as a version, and Telegram
    sends many reaction changes as edit events, which would use up the budget
    and drop real text edits.

    HOW IT WORKS:
    - Uses a sliding time window to count deletions per chat
    - Operations are applied IMMEDIATELY if under threshold
    - Once threshold exceeded, chat is blocked for remainder of window

    PARAMETERS:
    - THRESHOLD (default 10): Max deletions allowed in the time window
    - WINDOW_SECONDS (default 30): Sliding time window for counting deletions

    EXAMPLE:
    - User deletes 2 messages → both applied immediately ✓
    - User deletes 10 messages over 30s → all applied ✓
    - Attacker deletes 50 messages in 10s → first 10 applied, remaining 40 blocked ✓

    This provides RATE LIMITING - normal usage works, mass attacks are capped.
    For zero deletions from backup, disable LISTEN_DELETIONS entirely.
    """

    def __init__(
        self,
        threshold: int = 10,
        window_seconds: int = 30,
    ):
        """
        Args:
            threshold: Max operations allowed per chat in the time window
            window_seconds: Sliding window for counting operations
        """
        self.threshold = threshold
        self.window_seconds = window_seconds
        self.window = timedelta(seconds=window_seconds)

        # Operation history for sliding window: {chat_id: deque of timestamps}
        self._operation_history: dict[int, deque[datetime]] = {}

        # Blocked chats: {chat_id: (blocked_until, reason, blocked_count)}
        self._blocked: dict[int, tuple[datetime, str, int]] = {}

        self._running = False

        # Statistics
        self.stats = {
            "operations_applied": 0,
            "operations_blocked": 0,
            "rate_limits_triggered": 0,
            "chats_rate_limited": set(),
        }
        # When the limiter last tripped (UTC), for the status payload.
        self.last_trip_at: datetime | None = None

    def start(self):
        """Start the protector."""
        self._running = True
        logger.info(f"🛡️ Rate limiter active: max {self.threshold} deletions per {self.window_seconds}s per chat")

    async def stop(self):
        """Stop the protector."""
        self._running = False

    def is_blocked(self, chat_id: int) -> tuple[bool, str]:
        """Check if a chat is currently rate-limited."""
        if chat_id in self._blocked:
            blocked_until, reason, _ = self._blocked[chat_id]
            if datetime.now() < blocked_until:
                return True, reason
            else:
                # Block expired
                del self._blocked[chat_id]
                logger.info("🔓 Rate limit expired for chat")
        return False, ""

    def _count_ops_in_window(self, chat_id: int) -> int:
        """Count operations in the sliding time window for a chat."""
        if chat_id not in self._operation_history:
            return 0

        now = datetime.now()
        cutoff = now - self.window

        # Clean old entries and count
        history = self._operation_history[chat_id]
        while history and history[0] < cutoff:
            history.popleft()

        return len(history)

    def _record_operation(self, chat_id: int):
        """Record an operation timestamp for sliding window tracking."""
        if chat_id not in self._operation_history:
            self._operation_history[chat_id] = deque()
        self._operation_history[chat_id].append(datetime.now())

    def check_operation(self, chat_id: int, operation_type: str) -> tuple[bool, str]:
        """
        Check if an operation should be allowed.

        Returns (allowed, reason):
            - (True, "allowed") if operation can proceed
            - (False, reason) if chat is rate-limited
        """
        # Check if already blocked
        blocked, reason = self.is_blocked(chat_id)
        if blocked:
            self.stats["operations_blocked"] += 1
            # Count it against the chat's block too, or the shutdown summary
            # reports only the deletion that tripped the limit.
            blocked_until, block_reason, blocked_count = self._blocked[chat_id]
            self._blocked[chat_id] = (blocked_until, block_reason, blocked_count + 1)
            return False, f"RATE LIMITED: {reason}"

        # Record this operation
        self._record_operation(chat_id)

        # Check sliding window
        ops_in_window = self._count_ops_in_window(chat_id)

        if ops_in_window > self.threshold:
            # Rate limit triggered - block further operations
            block_until = datetime.now() + self.window
            reason = f"Rate limit: {ops_in_window} {operation_type}s in {self.window_seconds}s (max: {self.threshold})"
            self._blocked[chat_id] = (block_until, reason, ops_in_window - self.threshold)

            # Update stats
            self.stats["rate_limits_triggered"] += 1
            self.stats["operations_blocked"] += 1
            self.stats["chats_rate_limited"].add(chat_id)
            self.last_trip_at = datetime.now(UTC)

            logger.warning("=" * 70)
            logger.warning("🛡️ RATE LIMIT TRIGGERED")
            logger.warning(f"   Operation type: {operation_type}")
            logger.warning(f"   Operations in {self.window_seconds}s: {ops_in_window} (max: {self.threshold})")
            logger.warning(f"   First {self.threshold} were applied, remaining blocked")
            logger.warning(f"   Chat blocked until: {block_until}")
            logger.warning("=" * 70)

            return False, reason

        # Operation allowed
        self.stats["operations_applied"] += 1
        return True, "allowed"

    def get_stats(self) -> dict[str, Any]:
        """Get rate limiter statistics."""
        return {
            "operations_applied": self.stats["operations_applied"],
            "operations_blocked": self.stats["operations_blocked"],
            "rate_limits_triggered": self.stats["rate_limits_triggered"],
            "chats_rate_limited": len(self.stats["chats_rate_limited"]),
            "currently_blocked": len([c for c in self._blocked if datetime.now() < self._blocked[c][0]]),
        }

    def get_blocked_chats(self) -> dict[int, tuple[str, int]]:
        """Get currently rate-limited chats."""
        now = datetime.now()
        return {
            chat_id: (reason, blocked_count)
            for chat_id, (blocked_until, reason, blocked_count) in self._blocked.items()
            if now < blocked_until
        }


class _ReactionSnapshot(NamedTuple):
    counts: list[dict]
    received_at: datetime


class TelegramListener:
    """
    Real-time event listener for Telegram.

    Catches message edits and deletions as they happen and updates the database.
    It holds the session folder while it runs, so no other process can use
    it. For backups and live updates together, run the schedule command.

    RATE LIMITING PROTECTION:
    Uses a sliding window to limit deletions per chat. Edits are not limited,
    since an edit keeps the earlier text and its formatting as a version.
    Normal usage (deleting
    a few messages) works instantly. Mass operations (deleting 50+ messages)
    are blocked after the threshold, protecting most of your backup.

    Example: threshold=10, window=30s
    - Delete 2 messages → both applied ✓
    - Delete 50 messages in 10s → first 10 applied, remaining 40 blocked ✓

    Safety features:
    - LISTEN_EDITS: Only sync edits if enabled (default: true)
    - LISTEN_DELETIONS: Sync deletions with rate limiting (default: false,
      so nothing is removed from the backup unless it is turned on)
    """

    def __init__(
        self,
        config: Config,
        db: DatabaseAdapter,
        client: TelegramClient | None = None,
        *,
        account_id: int | None = None,
        account: AccountConfig | None = None,
        account_resolver=None,
    ):
        """
        Initialize the listener.

        Args:
            config: Configuration object
            db: Database adapter (must be initialized)
            client: Optional existing TelegramClient to use (for shared connection).
                   If not provided, will create a new client in connect().
            account_id: accounts.id every row written by this listener belongs to.
                May be None only when ``account_resolver`` is given.
            account: The configured account this listener captures for (session
                file and API credentials for the own-client path). Defaults to
                ``config.accounts[0]`` — the synthesized legacy account in a
                zero-config deployment.
            account_resolver: Optional ``async (client, db) -> int`` awaited by
                connect() once the client is proven authorized — and before any
                event handler is registered — yielding the accounts.id. Needed
                by the own-client path, where no client exists before connect()
                and the row is keyed on the Telegram user id.
        """
        if account_id is None and account_resolver is None:
            raise ValueError("account_id or account_resolver is required")
        self.config = config
        self.config.validate_credentials()
        self.db = db
        self.account_id = account_id
        self.account = account if account is not None else config.accounts[0]
        self._account_resolver = account_resolver
        self.client: TelegramClient | None = client
        self._owns_client = client is None  # Track if we created the client
        self._running = False
        self._tracked_chat_ids: set[int] = set()
        # Supergroups adopted via FOLLOW_CHAT_MIGRATIONS (#228). Kept as a
        # dedicated set (not just folded into _tracked_chat_ids) so whitelist
        # mode — which ignores _tracked_chat_ids — can still process them.
        self._followed_live: set[int] = set()

        # Zero-footprint mass operation protection
        self._protector = MassOperationProtector(
            threshold=config.mass_operation_threshold,
            window_seconds=config.mass_operation_window_seconds,
        )

        # Reaction debounce buffer (#219): a hot message fires many reaction updates,
        # each a full snapshot, so we coalesce per (chat_id, message_id) keeping only
        # the latest and flush on a timer — one reconcile + one broadcast per window.
        # Kept separate from the MassOperationProtector so a reaction storm can never
        # rate-limit deletions in the same chat.
        self._reaction_pending: dict[tuple[int, int], _ReactionSnapshot] = {}
        self._reaction_flush_task: asyncio.Task | None = None

        # Stamps listener_heartbeat while run() runs (see _heartbeat_loop).
        self._heartbeat_task: asyncio.Task | None = None
        # When any handler last ran (UTC). Kept in memory and written with the
        # heartbeat, so a busy chat costs no extra database write.
        self._last_update_at: datetime | None = None
        # The listener state values last written by _write_listener_state.
        self._written_state: dict[str, str] = {}

        # Fetches the files of new custom emoji while run() runs (_custom_emoji_loop).
        self._custom_emoji_task: asyncio.Task | None = None

        # Caps concurrent live media downloads (LISTENER_MEDIA_CONCURRENCY).
        self._media_download_slots = asyncio.Semaphore(LISTENER_MEDIA_CONCURRENCY)

        # Real-time notifier for viewer WebSocket updates
        self._notifier: RealtimeNotifier | None = None

        # Immediate transcriptions of just-downloaded voice messages, retained
        # so the handler never waits on the server (docs/TRANSCRIPTION.md).
        self._transcription_tasks: set[asyncio.Task] = set()

        # Callbacks handed to client.add_event_handler, kept so stop() can detach
        # them again. Telethon only ever appends, and the scheduler builds a NEW
        # listener on the SAME shared client after every network blip, so without
        # this every restart left another live instance dispatching the same
        # updates: duplicate writes, duplicate broadcasts, duplicate downloads.
        self._registered_handlers: list = []

        # Statistics
        self.stats = {
            "edits_received": 0,
            "edits_applied": 0,
            "edits_skipped": 0,  # No-op edits (already current / older evidence)
            # Edits of a message the archive had not stored yet, stored through
            # the new-message path. No live frame for them, and no webhook
            # unless the message is itself still being stored as new.
            "edits_stored_as_new": 0,
            "deletions_received": 0,
            "deletions_applied": 0,
            "deletions_skipped": 0,  # Skipped due to LISTEN_DELETIONS=false
            "new_messages_received": 0,
            "new_messages_saved": 0,
            "reactions_received": 0,
            "reactions_applied": 0,
            "bursts_intercepted": 0,
            "operations_discarded": 0,
            "webhook_sent": 0,
            "webhook_failed": 0,
            "webhook_dropped": 0,
            "snapshots_kept": 0,  # Later poll or link-preview states kept (message_snapshots)
            "errors": 0,
            "start_time": None,
        }

        # UpdateMessagePoll names a poll, not a message. poll id -> (expiry on
        # the monotonic clock or None, the archived (chat_id, message_id,
        # reply_to_top_id) that hold it; the topic keeps SKIP_TOPIC_IDS in force). Finding a poll reads the messages table, so the answer is
        # kept: a found poll until it leaves the cache, a poll not archived
        # (yet) for POLL_LOOKUP_MISS_SECONDS.
        self._poll_messages: dict[int, tuple[float | None, list[tuple[int, int, int | None]]]] = {}

        # (chat_id, message_id) of new messages whose handler is still running.
        # Handlers run concurrently, so an edit right after the message can
        # reach the archive first and store it through the back-fill path. This
        # tells that message, which is new, from an old one an edit surfaced.
        self._new_messages_in_flight: set[tuple[int, int]] = set()

        # Outbound event webhook (#336): fires on listener-applied edits and
        # deletions, and on new messages when message_new is selected. Inert
        # unless EVENT_WEBHOOK_ENABLED with a valid URL.
        self._event_webhook = EventWebhookSender(self.config, self.stats)

        # Log safety settings
        logger.info("=" * 70)
        logger.info("🛡️ TelegramListener initialized with ZERO-FOOTPRINT PROTECTION")
        logger.info("=" * 70)
        logger.info(f"  LISTEN_EDITS: {config.listen_edits}")
        if config.listen_deletions:
            logger.warning("  ⚠️ LISTEN_DELETIONS: true - Deletions will be processed (with protection)")
            logger.info(f"  DELETION_MODE: {getattr(config, 'deletion_mode', 'soft')}")
        else:
            logger.info("  LISTEN_DELETIONS: false (backup fully protected)")
        if config.listen_new_messages:
            logger.info("  LISTEN_NEW_MESSAGES: true - New messages saved in real-time!")
            if config.listen_new_messages_media:
                logger.info("  LISTEN_NEW_MESSAGES_MEDIA: true - Media downloaded immediately!")
            else:
                logger.info("  LISTEN_NEW_MESSAGES_MEDIA: false (media on scheduled backup)")
        else:
            logger.info("  LISTEN_NEW_MESSAGES: false (saved on scheduled backup)")
        if config.listen_reactions:
            logger.info("  LISTEN_REACTIONS: true - Reactions captured in real-time (aggregate, best-effort)")
        else:
            logger.info("  LISTEN_REACTIONS: false (reactions on scheduled backup)")
        if config.skip_topic_ids:
            total = sum(len(t) for t in config.skip_topic_ids.values())
            logger.info(f"  SKIP_TOPIC_IDS: {total} topic(s) excluded across {len(config.skip_topic_ids)} chat(s)")
        logger.info(
            f"  Mass-deletion rate limit: first {config.mass_operation_threshold} deletions per chat per "
            f"{config.mass_operation_window_seconds}s window are applied, the rest blocked"
        )
        logger.info("=" * 70)

    @classmethod
    async def create(
        cls,
        config: Config,
        client: TelegramClient | None = None,
        *,
        account_id: int | None = None,
        account: AccountConfig | None = None,
        account_resolver=None,
    ) -> TelegramListener:
        """
        Factory method to create TelegramListener with initialized database.

        Args:
            config: Configuration object
            client: Optional existing TelegramClient to use (for shared connection)
            account_id: accounts.id every row written by this listener belongs to
                (omit only when ``account_resolver`` is given)
            account: The configured account to listen for (see ``__init__``)
            account_resolver: Deferred accounts.id resolution (see ``__init__``)

        Returns:
            Initialized TelegramListener instance
        """
        db = await create_adapter()
        return cls(config, db, client=client, account_id=account_id, account=account, account_resolver=account_resolver)

    async def attach(self) -> None:
        """Load the tracked chats, start the notifier and register the handlers.

        No Telegram request is made here, so the scheduler can call it before it
        heals a shared client: Telethon's update loop starts inside connect(),
        and a difference it fetches there goes only to the handlers attached at
        that moment. Idempotent: a second call registers nothing new.
        """
        if self._registered_handlers:
            return
        if self.client is None:
            raise RuntimeError("attach() needs a client")
        if self.account_id is None:
            raise RuntimeError("attach() needs a resolved account")

        # Load tracked chat IDs from database
        await self._load_tracked_chats()

        # Initialize real-time notifier (auto-detects PostgreSQL vs SQLite).
        # Bound to THIS listener's own manager — never re-resolved from the
        # process global: a cron backup starting inside connect()'s await
        # window reassigns that global with a fresh engine, and its run-end
        # dispose() would then tear the pool down under the notifier.
        if self._notifier is None:
            self._notifier = RealtimeNotifier(self.db.db_manager)
            await self._notifier.init()
            logger.info("Real-time notifier initialized")

        # Register event handlers
        self._register_handlers()

        logger.info("Event handlers registered")

    async def connect(self) -> None:
        """
        Connect to Telegram, set up event handlers and catch up.

        If a client was provided in __init__, verifies it's connected.
        Otherwise, creates a new client and connects. Ends with
        ``client.catch_up()``, once the handlers are attached: the official apps
        ask for updates.getDifference on every new session, and this is the same
        request, so updates Telegram queued while this client was not listening
        reach the handlers instead of being dropped. On a client's first
        connect the difference starts from the update state saved in the
        session file (#611), so a process restart replays what it missed too.
        """
        # If using shared client, just verify it's connected
        if self.client is not None and not self._owns_client:
            if not self.client.is_connected():
                raise RuntimeError("Shared client is not connected")
            # This branch has no authorization check of its own. It used to get
            # one by accident: the old log line read me.first_name, and get_me()
            # returns None on an unauthorized session, so an AttributeError blew
            # up connect(). Removing the account name from the log (#272) would
            # have removed that signal too and left the listener attaching
            # handlers to a revoked session in silence, so ask the question
            # directly — is_user_authorized() actually raises, get_me() does not.
            if not await self.client.is_user_authorized():
                raise RuntimeError("Shared client session is not authorized")
            logger.info("Connected")
        else:
            # Create new client
            # Every client that owns a session holds its lock (library callers too).
            hold_session_lock_for(self.account.session_path)
            logger.info(f"Using Telethon session database: {self.account.session_path}.session")
            self.client = TelegramClient(
                self.account.session_path,
                self.account.api_id,
                self.account.api_hash,
                **self.config.get_telegram_client_kwargs(),
            )
            self._owns_client = True
            # Before connect(): Telethon's keepalive overwrites the saved state.
            await remember_saved_state(self.client)

            # Connect and authenticate
            await self.client.connect()

            if not await self.client.is_user_authorized():
                logger.error("❌ Session not authorized!")
                logger.error("Please run the authentication setup first.")
                raise RuntimeError("Session not authorized. Please run authentication setup.")

            # Authorization already proven by the check above; no get_me() needed.
            logger.info("Connected")

        # Resolve which accounts row this login writes under, now that the
        # client is proven authorized. This MUST happen before handlers are
        # registered below: a handler firing with an unresolved account_id
        # would file its rows under the wrong account. Logs nothing at INFO,
        # so the single-account startup output is unchanged.
        if self._account_resolver is not None and self.account_id is None:
            self.account_id = await self._account_resolver(self.client, self.db)

        # A no-op when the scheduler attached before healing the client.
        await self.attach()

        # Ask Telegram for what this client missed, now that every handler is
        # attached (Telethon's own advice for catch_up). It queues
        # updatesTooLong, so the update loop sends updates.getDifference. On the
        # client's first connect that difference starts from the update state
        # saved in the session file, loaded just below (once per client); after
        # that, from the state Telethon holds in memory. A FloodWait postpones
        # it to the next gap or Telethon's 15-minute deadline without moving
        # pts. A TooLong answer drops the gap; update_state logs it, and
        # SYNC_DELETIONS_EDITS or the full pass recovers it.
        await resume_saved_state(self.client, self.config)
        await self.client.catch_up()
        logger.info("Catch-up requested")

    async def _load_tracked_chats(self) -> None:
        """Load list of chat IDs we're backing up (to filter events)."""
        try:
            chats = await self.db.get_all_chats(account_id=self.account_id)
            tracked = {chat["id"] for chat in chats}
            # Supergroups adopted via FOLLOW_CHAT_MIGRATIONS (#228): keep them in
            # a dedicated set AND fold into the type-based tracked set, so the new
            # supergroup is captured live from listener start (even before its chat
            # row is persisted) in BOTH whitelist and type-based modes.
            followed = await self._load_followed_migration_ids()
            # Assigned only after BOTH loads succeed, so a failure part-way
            # through cannot leave the two sets inconsistent.
            self._followed_live = followed
            self._tracked_chat_ids = tracked | followed
            logger.info(f"Tracking {len(self._tracked_chat_ids)} chats for real-time updates")
        except Exception as e:
            # A transient refresh failure must not shrink the live capture
            # scope: every handler gates on _tracked_chat_ids, so replacing a
            # serving set with an empty one silently stops ALL real-time
            # capture until the next scheduled backup reloads it (hours by
            # default) — and edits/deletions in that window are exactly what
            # the listener exists to catch. Keep the previous known-good sets.
            if self._tracked_chat_ids:
                logger.warning(
                    f"Could not refresh tracked chats ({e.__class__.__name__}); "
                    f"keeping the previous set of {len(self._tracked_chat_ids)} chats"
                )
            else:
                logger.warning(
                    f"Could not load tracked chats ({e.__class__.__name__}); "
                    "real-time capture stays disabled until a load succeeds"
                )

    async def _load_followed_migration_ids(self) -> set[int]:
        """Read adopted-supergroup ids from the metadata KV (#228).

        Empty unless FOLLOW_CHAT_MIGRATIONS is on. A missing or malformed
        value degrades to an empty set — that is a real observation. A
        DATABASE failure raises instead: swallowing it here would hand
        _load_tracked_chats an empty set that looks like success, silently
        dropping every followed supergroup from the live scope — the exact
        failure mode its keep-previous-scope guard exists to stop.
        """
        if not getattr(self.config, "follow_chat_migrations", False):
            return set()
        raw = await self.db.get_metadata(account_metadata_key("followed_migrations", self.account_id))
        if not raw:
            return set()
        try:
            loaded = json.loads(raw)
        except ValueError, TypeError:
            logger.warning("Malformed followed_migrations metadata; ignoring")
            return set()
        if isinstance(loaded, list):
            return {x for x in loaded if isinstance(x, int)}
        return set()

    def _get_marked_id(self, entity_or_peer) -> int:
        """
        Get the marked ID for an entity (with -100 prefix for channels/supergroups).
        """
        try:
            return get_peer_id(entity_or_peer)
        except Exception:
            # Fallback for raw IDs
            if hasattr(entity_or_peer, "id"):
                return entity_or_peer.id
            return entity_or_peer

    async def _notify_update(self, notification_type: str, data: dict) -> None:
        """
        Send a real-time notification to the viewer.

        Args:
            notification_type: Type of notification ('edit', 'delete', 'new_message')
            data: Notification data (must include 'chat_id')
        """
        if self._notifier is None:
            return

        try:
            from .realtime import NotificationType

            # Map string types to enum
            type_map = {
                "edit": NotificationType.EDIT,
                "delete": NotificationType.DELETE,
                "new_message": NotificationType.NEW_MESSAGE,
                "pin": NotificationType.PIN,
                "reaction": NotificationType.REACTION,
            }

            nt = type_map.get(notification_type)
            if nt is None:
                logger.warning(f"Unknown notification type: {notification_type}")
                return

            chat_id = data.get("chat_id", 0)
            await self._notifier.notify(nt, chat_id, data, account_id=self.account_id)
        except Exception as e:
            logger.debug(f"Failed to send notification: {e}")

    def _buffer_reaction_snapshot(
        self, chat_id: int, message: object, received_at: datetime, *, overwrite: bool = True
    ) -> None:
        """Feed a message's reaction snapshot into the debounce buffer (#221).

        Skips when the reactions feature is off, when the message carries no
        reactions object at all (an edit or new message without one conveys NO
        information — treating it as an authoritative empty snapshot could
        tombstone reactions observed moments earlier), and when Telegram marks
        the object ``min`` (partial; documented to omit the current user's own
        reactions, so reconciling it could falsely remove a self-reaction).

        ``overwrite=False`` is for producers whose capture-to-write path crosses
        an await (the new-message handler): a snapshot buffered meanwhile by the
        live reaction handler is strictly fresher and must win. Synchronous
        capture-and-write producers keep arrival order and may overwrite.
        """
        if not self.config.listen_reactions:
            return
        reactions_obj = getattr(message, "reactions", None)
        if reactions_obj is None or getattr(reactions_obj, "min", False):
            return
        observed = extract_reactions(reactions_obj)
        if observed is None:
            return
        key = (chat_id, message.id)
        snapshot = _ReactionSnapshot(observed, received_at)
        if overwrite:
            self._reaction_pending[key] = snapshot
        else:
            self._reaction_pending.setdefault(key, snapshot)
        self.stats["reactions_received"] += 1

    async def _flush_reactions(self) -> None:
        """Reconcile and broadcast the coalesced reaction snapshots (#219).

        Drains the debounce buffer atomically (swap-then-process) so handlers can
        keep buffering while this runs. Each entry is a full snapshot, so a single
        reconcile per message is loss-free. PII: log error classes only.
        """
        if not self._reaction_pending:
            return
        pending = self._reaction_pending
        self._reaction_pending = {}
        for (chat_id, message_id), (observed, received_at) in pending.items():
            try:
                outcome = await self.db.reconcile_reactions(
                    message_id,
                    chat_id,
                    observed,
                    account_id=self.account_id,
                    mark_removed=True,
                    source="listener",
                    observed_at=received_at,
                )
                if outcome == "reconciled":
                    self.stats["reactions_applied"] += 1
                    await self._notify_update(
                        "reaction",
                        {"chat_id": chat_id, "message_id": message_id, "reactions": observed},
                    )
            except Exception as e:
                self.stats["errors"] += 1
                logger.error(f"Error reconciling reactions: {type(e).__name__}")

    async def _reaction_flush_loop(self) -> None:
        """Periodically flush the reaction debounce buffer while the listener runs."""
        try:
            while self._running:
                await asyncio.sleep(self.config.reaction_debounce_seconds)
                await self._flush_reactions()
        except asyncio.CancelledError:
            raise

    def _get_deletion_mode(self) -> str:
        """Return configured deletion mode, defaulting to soft (keep and mark deleted)."""
        mode = getattr(self.config, "deletion_mode", "soft")
        return "soft" if mode == "soft" else "hard"

    async def _webhook_chat_title(self, chat_id: int) -> str:
        """Archive-sourced chat title for webhook contexts.

        Sourced from the archive, not the event, so it works for peerless
        deletions where event.get_chat() is impossible. Private chats compose
        a display name from first/last/username; "" = blank-per-missing rule.
        """
        chat = await self.db.get_chat_by_id(chat_id, account_id=self.account_id)
        if not chat:
            return ""
        if chat.get("title"):
            return chat["title"]
        name = " ".join(p for p in (chat.get("first_name"), chat.get("last_name")) if p)
        if chat.get("username"):
            name = f"{name} (@{chat['username']})" if name else chat["username"]
        return name

    async def _fire_event_webhook(self, event: str, chat_id: int, *, is_outgoing: object, **fields) -> None:
        """Build the context and hand off to the sender; never raises into a handler.

        ``is_outgoing`` is required and always rendered 0 or 1: the default
        body carries it unquoted, so a blank would break the JSON.
        """
        try:
            if not self._event_webhook.wants(event, chat_id):
                return
            context = {
                "event": event,
                "chat_id": chat_id,
                "account_id": self.account_id,
                "chat_title": await self._webhook_chat_title(chat_id),
                "is_outgoing": 1 if is_outgoing else 0,
                **fields,
            }
            self._event_webhook.fire(event, context)
        except Exception as e:
            # PII rule: exception class name only — no chat ids, no content.
            logger.debug("Event webhook fire skipped: %s", type(e).__name__)

    async def _apply_message_deletion(self, chat_id: int, message_id: int) -> None:
        """Apply a Telegram deletion event according to DELETION_MODE."""
        deletion_mode = self._get_deletion_mode()

        if deletion_mode == "soft":
            deleted_at = utcnow_naive()
            prior = await self.db.mark_message_deleted(
                chat_id, message_id, deleted_at=deleted_at, account_id=self.account_id
            )
            event_date = deleted_at
            logger.debug("🗑️ Deletion marked")
            await self._notify_update(
                "delete",
                {
                    "chat_id": chat_id,
                    "message_id": message_id,
                    "deletion_mode": "soft",
                    "deleted_at": deleted_at.isoformat(),
                },
            )
        else:
            prior = await self.db.delete_message(chat_id, message_id, account_id=self.account_id)
            # Telegram delete events carry no timestamp; observation time it is.
            event_date = utcnow_naive()
            logger.debug("🗑️ Deletion applied")
            await self._notify_update(
                "delete",
                {"chat_id": chat_id, "message_id": message_id, "deletion_mode": "hard"},
            )

        # Fire the event webhook post-commit. prior=None means never archived;
        # a truthy prior is_deleted means an already-tombstoned re-mark — both
        # skipped so delivery stays exactly-once per archived message.
        if prior is not None and not prior.get("is_deleted"):
            await self._fire_event_webhook(
                "message_deleted",
                chat_id,
                message_id=message_id,
                sender_id=prior.get("sender_id"),
                sender_name=prior.get("sender_name"),
                date=event_date,
                text=prior.get("text"),
                media_type=prior.get("media_type"),
                is_outgoing=prior.get("is_outgoing"),
            )

    @staticmethod
    def _event_chat_type_hints(event: events.NewMessage.Event) -> tuple[bool | None, bool | None, bool | None]:
        """The (is_user, is_group, is_channel) hints for _should_process_chat.

        NewMessage and MessageEdited events carry their peer type
        (PeerUser/PeerChat/PeerChannel) synchronously via _chat_peer, with no
        entity fetch, so a chat never backed up before can be matched against
        CHAT_TYPES right now instead of being dropped until the next scheduled
        backup adds it to _tracked_chat_ids.

        Telethon's event.is_channel is True for BOTH broadcast channels and
        megagroups (any PeerChannel), while event.is_group is True for
        megagroups too, so a megagroup would otherwise set both flags and could
        match a channels-only CHAT_TYPES filter it should be excluded from.
        _get_chat_type() already treats a megagroup as "group", never
        "channel"; this mirrors that.
        """
        is_user, is_group, is_channel = event.is_private, event.is_group, event.is_channel
        if is_channel and is_group is None:
            # Telethon's is_group is None for a PeerChannel whose broadcast flag
            # it can't see (chat entity absent from the update). Megagroup vs
            # broadcast is unknowable here, so don't guess: drop the hints and
            # take the conservative no-hint path.
            return None, None, None
        if is_channel and is_group:
            is_channel = False
        return is_user, is_group, is_channel

    def _should_process_chat(
        self,
        chat_id: int,
        *,
        is_user: bool | None = None,
        is_group: bool | None = None,
        is_channel: bool | None = None,
    ) -> bool:
        """
        Check if we should process events for this chat.

        Two modes:

        MODE 1 - Whitelist Mode (CHAT_IDS is set):
            Only process events for chats explicitly listed in CHAT_IDS, plus
            any supergroup adopted via FOLLOW_CHAT_MIGRATIONS (#228).

        MODE 2 - Type-based Mode:
            Process if:
            - Chat is in our tracked list (backed up at least once), OR
            - The caller already knows the chat's type (is_user/is_group/
              is_channel) and the full scheduled-backup decision
              (config.should_backup_chat: excludes first, include lists as
              whitelists, then CHAT_TYPES) accepts it, OR
            - Without type info: chat is in an explicit include list

        The is_user/is_group/is_channel kwargs let a caller that already has
        cheap, no-network type info (e.g. NewMessage.Event.is_private/
        is_group/is_channel, derived from the update's peer) evaluate a
        brand-new, never-tracked chat immediately - without them, a chat
        we've never backed up falls through to "conservative: only explicit
        include lists match", i.e. first contact from someone we've never
        chatted with is invisible to the listener until the next scheduled
        backup discovers it. With them, the decision is should_backup_chat()
        - the same one the scheduled backup applies - so a chat the exclude
        lists or an include-whitelist would keep out of the archive is never
        live-captured either. Bots can't be distinguished from regular users
        this way (that needs the sender entity, which isn't synchronously
        available), so is_user=True is passed for both - a first DM from a
        bot is evaluated against CHAT_TYPES' "private" bucket rather than
        "bots" until the next scheduled backup reclassifies it.
        """
        # MODE 1: Whitelist Mode - CHAT_IDS takes absolute priority. Followed
        # migrations are added explicitly (not via _tracked_chat_ids, which
        # whitelist mode ignores) so a migrated supergroup keeps flowing live.
        if self.config.whitelist_mode:
            return chat_id in self.config.chat_ids or chat_id in self._followed_live

        # MODE 2: Type-based Mode
        # First, check if it's in our tracked chats
        if chat_id in self._tracked_chat_ids:
            return True

        # With type info in hand, an untracked chat gets exactly the
        # scheduled backup's decision - excludes first, include lists as
        # whitelists, then CHAT_TYPES. Never the bare type filter: a chat
        # the exclude lists (or an include-whitelist) keep out of the
        # archive must not be live-captured either.
        if is_user is not None or is_group is not None or is_channel is not None:
            return self.config.should_backup_chat(chat_id, bool(is_user), bool(is_group), bool(is_channel))

        # Without type info (edits/deletions/pins/reactions), stay
        # conservative: only explicit include-list membership matches, folder
        # membership included. This view reads the same per-account
        # FolderIncludeSnapshot the scheduled backup refreshes, so a chat dropped
        # into a configured folder is live-captured once a cycle has resolved it.
        if chat_id in self.config.global_include_ids or chat_id in self.config.global_include_folder_chat_ids:
            return True
        if chat_id in self.config.private_include_ids or chat_id in self.config.private_include_folder_chat_ids:
            return True
        if chat_id in self.config.groups_include_ids or chat_id in self.config.groups_include_folder_chat_ids:
            return True
        if chat_id in self.config.channels_include_ids or chat_id in self.config.channels_include_folder_chat_ids:
            return True

        return False

    def _get_chat_type(self, entity) -> str:
        """Determine chat type from Telethon entity."""
        from telethon.tl.types import Channel
        from telethon.tl.types import Chat as TelethonChat
        from telethon.tl.types import User as TelethonUser

        if isinstance(entity, TelethonUser):
            return "private"
        elif isinstance(entity, TelethonChat):
            return "group"
        elif isinstance(entity, Channel):
            return "channel" if not entity.megagroup else "group"
        return "unknown"

    async def _download_avatar(self, entity, chat_id: int) -> None:
        """
        Download the current profile photo/avatar for a chat or user.

        Called when a photo_changed event is detected to immediately
        update the avatar without waiting for the next scheduled backup.
        """
        try:
            avatar_path, _legacy_path = get_avatar_paths(self.config.media_path, entity, chat_id)

            if avatar_path is None:
                logger.debug("No avatar set")
                return

            # lexists short-circuits when an avatar (even a symlink whose
            # target is unreachable from this process) is already on disk,
            # so we don't try to overwrite an archive entry. Mirrors the
            # backup-flow guard in telegram_archive/telegram_backup.py (issue #143).
            if os.path.lexists(avatar_path):
                if os.path.islink(avatar_path) or os.path.getsize(avatar_path) > 0:
                    return

            result = await self.client.download_profile_photo(entity, file=avatar_path, download_big=False)
            if result:
                logger.info("📷 Avatar downloaded")
            else:
                logger.debug("No avatar available")
        except Exception as e:
            logger.warning(f"Failed to download avatar: {describe_exception(e)}")

    def _get_media_type(self, media) -> str | None:
        """Get media type as string.

        Delegates to the shared classifier: this used to be a byte-identical
        copy in each capture lane, which is how ``video_note`` ended up
        unimplemented in both at once.
        """
        return classify_media_type(media)

    def _get_media_filename(self, message, media_type: str, telegram_file_id: str | None = None) -> str:
        """Generate a filename for media."""
        # Try to get original filename from document
        original_name = None
        mime_type = None

        media_payload = downloadable_media_payload(message.media)
        if hasattr(media_payload, "document") and media_payload.document:
            doc = media_payload.document
            mime_type = getattr(doc, "mime_type", None)
            for attr in getattr(doc, "attributes", None) or ():
                if hasattr(attr, "file_name") and attr.file_name:
                    original_name = attr.file_name
                    break

        # Use Telegram file ID + original name for deduplication.
        # Length-budget the decorative name for constrained filesystems (#212).
        if original_name and telegram_file_id:
            return build_media_filename(telegram_file_id, original_name, self.config.max_filename_bytes)
        if original_name:
            return sanitize_media_filename(original_name)

        # No usable original name — shared fallback (message_utils) keeps this
        # identical to the backup module's ingest path for the same inputs.
        return fallback_media_filename(telegram_file_id, media_type, mime_type, message.id)

    def _capturable_media_type(self, message) -> str | None:
        """The message's media type when the live lane may store its file, else None.

        The video Telegram attaches to a YouTube link preview (#440) is declined
        exactly as the scheduled sweep declines it in _process_media, and so is
        media DOWNLOAD_MEDIA_TYPES / DOWNLOAD_DOCUMENT_MIME_TYPES leave out.
        Dropping the type (rather than refusing inside _download_media) also
        stops the media ROW being written, so the pending drain never sees it.
        The message, its text and its raw_data card are stored either way; the
        scheduled sweep records the metadata-only row on its next run.
        """
        if not message.media:
            return None
        media_type = self._get_media_type(message.media)
        if not self.config.download_youtube_videos and is_youtube_preview_video(message.media):
            return None
        if media_type and not media_download_allowed(self.config, message.media, media_type):
            return None
        return media_type

    async def _store_message_media(self, message, chat_id: int, media_type: str) -> dict | None:
        """Download a stored message's media and write its row; the WS media dict, or None.

        The message row must exist first (the media table's foreign key). Runs
        for a new message and for an edit that replaced the media. Returns the
        nested media dict the viewer's live row uses, or None when nothing was
        downloaded (LISTEN_NEW_MESSAGES_MEDIA off, SKIP_MEDIA, too large, failed).
        """
        if not (self.config.listen_new_messages_media and self.config.should_download_media_for_chat(chat_id)):
            return None
        telegram_file_id = media_file_id(message.media)
        try:
            # BEFORE the download, not after: if this message already has a row
            # whose file is on disk (an import, or a replay of a message we have
            # seen), downloading would fetch a second copy under the listener's
            # own filename, repoint the row at it and orphan the original. With
            # the file id, a row holding another file (an edit replaced the
            # media) is kept as a media version first and comes back empty.
            existing = await self.db.reconcile_media_row(
                chat_id,
                message.id,
                media_type,
                account_id=self.account_id,
                telegram_file_id=telegram_file_id,
                source="listener",
                edit_date=getattr(message, "edit_date", None),
                edit_hide=message_edit_hide(message),
            )
            if isinstance(existing, dict) and existing.get("superseded") is True:
                # The archive already holds newer media for this message.
                return None
            if media_type in MAP_PREVIEW_TYPES:
                return await self._store_map_preview(message, chat_id, media_type, existing)
            on_disk = (
                resolve_stored_media_path(existing.get("file_path"), self.config.media_path)
                if existing and existing.get("downloaded")
                else None
            )
            if on_disk and os.path.lexists(on_disk):
                return existing
            if existing and existing.get("downloaded") and visible_media_root(self.config.media_path) is None:
                # The media folder is not visibly there: the file is not known
                # to be gone, and a download would land beside the volume.
                return existing
            async with self._media_download_slots:
                download_result = await self._download_media(message, chat_id)
            if not download_result:
                return None
            media_path, media_file_name, content_hash = download_result
            # Create media record (FK to messages now satisfied). The row keeps
            # whatever id it was first filed under: an edit that swaps the
            # media's kind would otherwise plant a second row, the same way a
            # reclassified round video did in the sweep.
            media_id = existing["id"] if existing else f"{chat_id}_{message.id}_{media_type}"
            # Same metadata the scheduled sweep records (#263) — without it
            # live-captured voice notes had a NULL duration and rendered
            # without it while sweep-captured ones showed it.
            media_attributes = extract_media_attributes(downloadable_media_payload(message.media))
            try:
                media_attributes["file_size"] = os.path.getsize(media_path)
            except OSError:
                pass  # Keep Telegram's reported size when the path isn't stat-able
            media_row = {
                "id": media_id,
                "message_id": message.id,
                "chat_id": chat_id,
                "type": media_type,
                "file_path": media_path,
                "file_name": media_file_name,
                "content_hash": content_hash,
                "downloaded": True,
                "download_date": utcnow_naive(),
                "telegram_file_id": telegram_file_id,
                # Date and path for the file when another writer stored other
                # media first: it is kept as an earlier media (insert_media).
                "version_date": media_read_date(message),
                "version_source": "listener",
                **media_attributes,
            }
            written_id = await self.db.insert_media(media_row, account_id=self.account_id)
            if written_id is None:
                # An edit replaced the media while this download ran: the file
                # is not the message's current media (insert_media kept it
                # with the earlier media when that is where it belongs).
                return None
            if isinstance(written_id, str):
                media_id = written_id
                media_row["id"] = written_id
            logger.debug("📎 Downloaded media")
            # A live voice message gets its transcript within seconds instead
            # of at the next drain.
            self._enqueue_transcription(media_row)
            # Mirror the DB row so the WS row matches what the next poll returns.
            return {
                "id": media_id,
                "type": media_type,
                "file_path": media_path,
                "file_name": media_file_name,
                "file_size": media_row["file_size"],
                "mime_type": media_row["mime_type"],
                "width": media_row["width"],
                "height": media_row["height"],
                "duration": media_row["duration"],
                "downloaded": True,
            }
        except Exception as e:
            logger.warning(
                f"Failed to download media for message {message.id}: {safe_detail(e, describe_exception(e))}"
            )
            return None

    async def _store_map_preview(self, message, chat_id: int, media_type: str, existing: dict | None) -> dict | None:
        """The map picture of a location, a venue or a live location, on its media row; the WS media dict, or None.

        The same helper the backup uses (``fetch_map_preview``), so the live
        frame carries the picture's url and the map shows in real time. A row
        that holds a picture already keeps it. When no picture was saved
        (Telegram did not serve one, a FloodWait, an error), nothing is
        written: the backup's next read of the message, or backfill-details,
        stores the row and tries again.
        """
        if isinstance(existing, dict) and is_map_preview_name(existing.get("file_name")):
            return existing
        # A long FloodWait pauses the pictures for as long as Telegram asked,
        # as the backup pauses them for its run: asking again inside the
        # window only lengthens it, on the client the backup shares.
        if time.monotonic() < getattr(self, "_map_previews_paused_until", 0.0):
            return None
        threshold = getattr(self.config, "media_flood_sleep_threshold", 60)
        if not isinstance(threshold, int) or isinstance(threshold, bool):
            threshold = 60
        result = await fetch_map_preview(
            self.client,
            message.media,
            os.path.join(self.config.media_path, str(chat_id)),
            flood_sleep_threshold=threshold,
        )
        if result.get("status") == "flood":
            seconds = result.get("seconds", 0)
            seconds = seconds if isinstance(seconds, (int, float)) and seconds > 0 else threshold
            self._map_previews_paused_until = time.monotonic() + seconds
            logger.warning(
                f"Map pictures paused for {int(seconds)}s after a FloodWait; backfill-details fetches the rest"
            )
            return None
        if result.get("status") != "saved":
            logger.debug(f"No map picture for a real-time capture ({result.get('status')})")
            return None
        media_id = existing["id"] if existing else f"{chat_id}_{message.id}_{media_type}"
        media_row = {
            "id": media_id,
            "message_id": message.id,
            "chat_id": chat_id,
            "type": media_type,
            "file_path": result["file_path"],
            "file_name": result["file_name"],
            "file_size": result["file_size"],
            "mime_type": result["mime_type"],
            "width": result["width"],
            "height": result["height"],
            "downloaded": True,
            "download_date": utcnow_naive(),
        }
        written_id = await self.db.insert_media(media_row, account_id=self.account_id)
        if written_id is None:
            return None
        return {
            "id": written_id if isinstance(written_id, str) else media_id,
            "type": media_type,
            "file_path": media_row["file_path"],
            "file_name": media_row["file_name"],
            "file_size": media_row["file_size"],
            "mime_type": media_row["mime_type"],
            "width": media_row["width"],
            "height": media_row["height"],
            "duration": None,
        }

    async def _keep_replaced_media(self, message, chat_id: int) -> str | None:
        """The media type when an edit replaced this message's photo or file, else None.

        Asks ``reconcile_media_row`` with the file id the message carries now.
        When the archived row holds another file, it is kept as a media version
        (with the text it was shown beside) and comes back empty under a new id.
        Runs before the edit's text is applied, so both versions carry the date
        the old state began. The new file is fetched by _store_message_media.
        """
        media = getattr(message, "media", None)
        if not media:
            return None
        media_type = self._get_media_type(media)
        telegram_file_id = media_file_id(media)
        if not media_type or telegram_file_id is None:
            return None
        row = await self.db.reconcile_media_row(
            chat_id,
            message.id,
            media_type,
            account_id=self.account_id,
            telegram_file_id=telegram_file_id,
            source="listener",
            edit_date=getattr(message, "edit_date", None),
            edit_hide=message_edit_hide(message),
        )
        if isinstance(row, dict) and row.get("replaced") is True:
            return media_type
        return None

    async def _current_media_row(self, chat_id: int, message_id: int, media_type: str) -> dict | None:
        """The message's media row for a live frame, or None when it has none.

        For an edit that replaced the media when the new file was not fetched
        at once: the row is then empty (no file) under its new id, and the
        viewer shows what the messages API would show for it.
        """
        try:
            row = await self.db.get_media_for_message(chat_id, message_id, media_type, account_id=self.account_id)
        except Exception as e:
            logger.debug(f"Could not read the media row for a live edit: {describe_exception(e)}")
            return None
        if not isinstance(row, dict):
            return None
        return row

    def _message_media_lock(self, chat_id: int, message_id: int) -> asyncio.Lock:
        """One lock per message for the handlers that write its media.

        Telethon runs handlers concurrently, so an edit can arrive while the
        new-message handler is still downloading the first file, or while an
        earlier edit downloads its own. Without the lock the edit finds no
        media row (or an old one) and the file it brings is never kept. The
        new-message handler holds it from the message insert to the media
        write, the edit handler from the media check to the new download.
        Weak values: a lock no handler holds goes away with its last user.
        """
        locks = getattr(self, "_media_locks", None)
        if locks is None:
            locks = weakref.WeakValueDictionary()
            self._media_locks = locks
        key = (chat_id, message_id)
        lock = locks.get(key)
        if lock is None:
            lock = asyncio.Lock()
            locks[key] = lock
        return lock

    async def _download_media(self, message, chat_id: int) -> tuple[str, str, str | None] | None:
        """
        Download media from a message.

        Returns (file_path, file_name, content_hash) if successful, None otherwise.
        """
        media = message.media
        media_type = self._get_media_type(media)

        if not media_type or media_type in METADATA_ONLY_MEDIA_TYPES:
            return None  # These don't have downloadable files

        try:
            # Get Telegram's file unique ID for deduplication. Webpage previews
            # keep their photo/document one level down — unwrap once.
            payload = downloadable_media_payload(media)
            telegram_file_id = media_file_id(media)

            # Check file size
            file_size = 0
            if hasattr(payload, "document") and payload.document:
                file_size = getattr(payload.document, "size", 0)
            elif hasattr(payload, "photo") and payload.photo:
                if hasattr(payload.photo, "sizes") and payload.photo.sizes:
                    # PhotoSizeProgressive (the full rendition) has no scalar
                    # .size, so max-by-getattr scored it 0 and a thumbnail won
                    # — the size gate then measured kilobytes for a photo of
                    # megabytes. _photo_size_bytes reads both shapes.
                    file_size = max(_photo_size_bytes(s) for s in payload.photo.sizes)

            max_size = self.config.get_max_media_size_bytes()
            if file_size > max_size:
                logger.debug(f"Skipping large media file: {file_size / 1024 / 1024:.2f} MB")
                return None

            # Create chat-specific media directory
            chat_media_dir = os.path.join(self.config.media_path, str(chat_id))
            os.makedirs(chat_media_dir, exist_ok=True)

            # Generate filename
            file_name = self._get_media_filename(message, media_type, telegram_file_id)
            file_path = os.path.join(chat_media_dir, file_name)

            # Telegram's exact byte count for a document: a download that ends
            # below it stopped early and is refused, never stored as complete
            # (download_and_shard_media checks it with dedup, _attempt without).
            declared = declared_document_size(message)

            # Download with deduplication if enabled
            content_hash = None
            if getattr(self.config, "deduplicate_media", True):
                # Global deduplication: use _shared directory for actual files
                shared_dir = os.path.join(self.config.media_path, "_shared")
                os.makedirs(shared_dir, exist_ok=True)

                async def _download_fn(tmp_path):
                    # absorb_media_floods raises a CLIENT-WIDE attribute, so it may only be
                    # held for one transfer attempt — never across the retry wrapper's flood
                    # sleeps, which would leave every other coroutine (the scheduled backup
                    # shares this client) silently sleeping inside Telethon for hours. Same
                    # ordering as the backup path's _fetch_media_bytes.
                    async def _attempt():
                        async with absorb_media_floods(
                            self.client, getattr(self.config, "media_flood_sleep_threshold", 0)
                        ):
                            return await self.client.download_media(message, tmp_path)

                    try:
                        return await call_with_flood_retry(_attempt, client=self.client)
                    except BaseException:
                        # Never leave a partial .part behind on failure or cancellation.
                        if os.path.exists(tmp_path):
                            try:
                                os.remove(tmp_path)
                            except OSError:
                                pass
                        raise

                shared_file_path, content_hash, kept_entry = await download_and_shard_media(
                    db=self.db,
                    download_coro=_download_fn,
                    shared_dir=shared_dir,
                    chat_media_dir=chat_media_dir,
                    file_name=file_name,
                    file_path=file_path,
                    logger=logger,
                    account_id=self.account_id,
                    declared_size=declared,
                )
                if kept_entry:
                    # The complete download, kept beside a short file it does
                    # not extend: the row names it.
                    file_path = kept_entry
                    file_name = os.path.basename(kept_entry)
                if not shared_file_path and not os.path.lexists(file_path):
                    return None
            else:
                # No deduplication - download directly. lexists short-circuits
                # the download when a symlink is already recorded, even if its
                # target is unreachable. A file shorter than Telegram declares
                # is the exception: it is downloaded again and replaced once
                # its bytes prove to be the start of the new ones.
                short_target = short_file_behind(file_path, os.path.join(self.config.media_path, "_shared"), declared)
                if not os.path.lexists(file_path) or short_target:
                    task_id = id(asyncio.current_task()) if asyncio.current_task() else 0
                    tmp_file_path = f"{file_path}.{os.getpid()}.{task_id}.part"
                    if os.path.exists(tmp_file_path):
                        os.remove(tmp_file_path)

                    async def _attempt():
                        async with absorb_media_floods(
                            self.client, getattr(self.config, "media_flood_sleep_threshold", 0)
                        ):
                            landed = await self.client.download_media(message, tmp_file_path)
                        check_complete_download(landed if isinstance(landed, str) else tmp_file_path, declared)
                        return landed

                    try:
                        actual_path = await call_with_flood_retry(_attempt, client=self.client)
                    except BaseException:
                        # Never leave a partial .part behind on failure or cancellation.
                        if os.path.exists(tmp_file_path):
                            try:
                                os.remove(tmp_file_path)
                            except OSError:
                                pass
                        raise
                    if short_target:
                        landed = finalize_atomic_download(
                            actual_path if isinstance(actual_path, str) else None, tmp_file_path, tmp_file_path
                        )
                        if not landed:
                            logger.warning("Media download did not produce a file")
                            return None
                        try:
                            kept = await asyncio.to_thread(
                                replace_short_file_or_keep_beside, short_target, landed, file_path
                            )
                        finally:
                            if os.path.exists(landed):
                                os.remove(landed)  # the private .part copy
                        if kept:
                            # The short file's bytes are not the start of the
                            # new ones: it stays, and the row names the
                            # complete download kept beside it.
                            logger.warning(
                                "Kept a new download beside a cut-short media file whose bytes differ from it"
                            )
                            file_path = kept
                            file_name = os.path.basename(kept)
                        else:
                            logger.info("Replaced a media file whose earlier download had stopped early")
                    else:
                        file_path = finalize_atomic_download(
                            actual_path if isinstance(actual_path, str) else None,
                            tmp_file_path,
                            file_path,
                        )
                    if not file_path or not os.path.exists(file_path):
                        logger.warning("Media download did not produce a file")
                        return None

            # Compute content hash only if not already obtained during dedup
            if not content_hash:
                resolved = file_path
                if os.path.islink(file_path):
                    resolved = os.path.realpath(file_path)
                content_hash = await compute_file_hash_async(resolved) if os.path.exists(resolved) else None

            # A: Telegram's own 320px video still. B: a local 320px still.
            # Both are best-effort; the viewer's ensure_thumbnail remains the
            # request-time fallback (C).
            try:
                await _cache_telegram_video_thumb(self.client, message, file_path, self.config.media_path, media_type)
            except Exception:
                pass
            try:
                await asyncio.to_thread(_pre_generate_thumbnail, file_path, self.config.media_path)
            except Exception:
                pass

            # Return the path as stored in DB (relative to media root)
            return f"{self.config.media_path}/{chat_id}/{file_name}", file_name, content_hash

        except Exception as e:
            logger.error(f"Error downloading media: {describe_exception(e)}")
            return None

    def _remember_poll_message(self, poll: dict | None, chat_id: int, message_id: int, topic_id: int | None) -> None:
        """Note which archived message holds a poll, and its forum topic, for the poll updates that name only the poll."""
        poll_id = poll.get("id") if isinstance(poll, dict) else None
        if not isinstance(poll_id, int):
            return
        _, known = self._poll_messages.get(poll_id, (None, []))
        if (chat_id, message_id, topic_id) not in known:
            known = [*known, (chat_id, message_id, topic_id)]
        self._poll_messages[poll_id] = (None, known)
        self._trim_poll_messages()

    def _trim_poll_messages(self) -> None:
        while len(self._poll_messages) > POLL_LOOKUP_CACHE_SIZE:
            self._poll_messages.pop(next(iter(self._poll_messages)))

    async def _archived_poll_messages(self, poll_id: int) -> list[tuple[int, int, int | None]]:
        """The archived (chat_id, message_id, topic id) of this account that hold the poll (``find_poll_messages``), cached."""
        cached = self._poll_messages.get(poll_id)
        now = time.monotonic()
        if cached is not None and (cached[0] is None or cached[0] > now):
            return cached[1]
        found = await self.db.find_poll_messages(poll_id, account_id=self.account_id)
        self._poll_messages[poll_id] = (None if found else now + POLL_LOOKUP_MISS_SECONDS, found)
        self._trim_poll_messages()
        return found

    async def _keep_snapshots(self, chat_id: int, message_id: int, observed: dict[str, dict]) -> None:
        """Keep the poll or link-preview state an event shows when it differs from the newest kept."""
        if not observed:
            return
        written = await self.db.record_message_snapshots(
            chat_id, message_id, observed, account_id=self.account_id, source="listener"
        )
        if written:
            self.stats["snapshots_kept"] += len(written)
            logger.debug("🗳️ Kept a later state (%s)", ", ".join(written))

    def _log_blocked_deletions(self, message_ids: list[int]) -> None:
        """One WARNING per deletion event the rate limiter refused, with the message ids.

        Ids only: the chat id stays out of the log (Logging Rules). The archive
        keeps these messages as they were; only a deletion sweep records them.
        """
        days = sync_deletions_edits_window(self.config)
        if self.config.sync_deletions_edits is True and days > 0 and sync_deletions_edits_older_budget(self.config) > 0:
            recovery = (
                f"SYNC_DELETIONS_EDITS is on with SYNC_DELETIONS_EDITS_DAYS={days:g}, so the next backup "
                f"records those posted in the last {days:g} days; older ones when the rotation "
                "(SYNC_DELETIONS_EDITS_OLDER_PER_RUN) reaches them"
            )
        elif self.config.sync_deletions_edits is True and days > 0:
            recovery = (
                f"SYNC_DELETIONS_EDITS is on with SYNC_DELETIONS_EDITS_DAYS={days:g}, so the next backup "
                f"records those posted in the last {days:g} days; older ones only on a full pass "
                "(SYNC_DELETIONS_EDITS_DAYS=0)"
            )
        elif self.config.sync_deletions_edits is True:
            recovery = "SYNC_DELETIONS_EDITS is on, so the next backup records them"
        else:
            recovery = "SYNC_DELETIONS_EDITS is off, so they stay unrecorded; enable it for a backup run to record them"
        logger.warning(
            f"🛡️ Rate limiter blocked {len(message_ids)} deletion(s), not applied, message ids: "
            f"{', '.join(str(message_id) for message_id in message_ids)}. {recovery}"
        )

    def _register_handlers(self) -> None:
        """Register Telethon event handlers."""

        @self.client.on(events.MessageEdited)
        async def on_message_edited(event: events.MessageEdited.Event) -> None:
            """
            Handle message edit events.

            Edits are applied at once and never pass through the mass-deletion
            guard: an edit keeps the earlier text and its formatting as a
            version, and a reaction-only
            edit event must not use up a budget that would then drop real
            text edits.
            """
            self._last_update_at = datetime.now(UTC)
            received_at = self._last_update_at.replace(tzinfo=None)
            # Check if edits are enabled
            if not self.config.listen_edits:
                return

            try:
                chat_id = self._get_marked_id(event.chat_id)

                # Same type hints as a new message: an edit is often the first
                # event of a chat never backed up yet (its message arrived while
                # the listener was away), and the not_found path below stores it.
                is_user, is_group, is_channel = self._event_chat_type_hints(event)
                if not self._should_process_chat(chat_id, is_user=is_user, is_group=is_group, is_channel=is_channel):
                    return

                # Skip edits in excluded forum topics
                message = event.message
                if self.config.should_skip_topic(chat_id, extract_topic_id(message)):
                    return

                # Reaction-carrying edits (#221): Telegram delivers some reaction
                # changes as genuine UpdateEditMessage events (Telethon #4635), which
                # our text-outcome early return below would otherwise discard. Harvest
                # them into the same debounce buffer as the live reaction handler,
                # BEFORE the text early return, so a reaction-only edit still
                # reconciles. Capture and write are synchronous here, so arrival
                # order is preserved and overwriting is correct.
                self._buffer_reaction_snapshot(chat_id, message, received_at)

                self.stats["edits_received"] += 1
                whole = await complete_rich_message(self.client, message)
                new_text = message_plain_text(message)
                edit_date = message.edit_date
                edit_hide = message_edit_hide(message)

                entities = message_entities(message)
                # Waits for a download of this message's media still running
                # in another handler, so the check below sees its row.
                async with self._message_media_lock(chat_id, message.id):
                    # An edit can replace the photo or file. The old media is kept as
                    # a version BEFORE the text moves, so the old media and the old
                    # text carry the same date in the edit history.
                    replaced_media_type = await self._keep_replaced_media(message, chat_id)

                    # Apply the edit immediately; count and broadcast only when the
                    # archive actually changed, so stats stay honest and the viewer
                    # never displays text the archive rejected as stale.
                    outcome, prior = await self.db.update_message_text(
                        chat_id=chat_id,
                        message_id=message.id,
                        new_text=new_text,
                        edit_date=edit_date,
                        account_id=self.account_id,
                        edit_hide=edit_hide,
                        entities=entities,
                        update_entities=True,
                        rich_message=message_rich_payload(message),
                        source="listener",
                        media_changed=replaced_media_type is not None,
                        text_may_be_truncated=not whole,
                    )
                    # The new file, beside the kept one, under the same rules as a
                    # new message's media (SKIP_MEDIA, size, type filters).
                    frame_media = None
                    if replaced_media_type is not None:
                        capturable_type = self._capturable_media_type(message)
                        if capturable_type is not None:
                            frame_media = await self._store_message_media(message, chat_id, capturable_type)
                        if frame_media is None:
                            # Not fetched now (not live, skipped, failed, or newer
                            # media already stored): the frame carries the row the
                            # archive holds, as the messages API shows it.
                            frame_media = await self._current_media_row(chat_id, message.id, replaced_media_type)
                # A poll's votes or closing, or a link preview Telegram filled
                # in or changed: kept beside the first capture whatever the text
                # did. A message not archived yet is stored below with both.
                if outcome != "not_found":
                    observed = {}
                    poll_state = extract_media_poll(message.media)
                    if poll_state is not None:
                        observed["poll"] = poll_state
                        self._remember_poll_message(poll_state, chat_id, message.id, extract_topic_id(message))
                    preview_state = extract_webpage_preview(message.media)
                    if preview_state is not None:
                        observed["preview"] = preview_state
                    await self._keep_snapshots(chat_id, message.id, observed)
                if outcome == "not_found":
                    # The archive has not stored this message yet: the backup has
                    # not reached it, or it arrived while the listener was away.
                    # Dropping the edit would lose the newest text, so store the
                    # message now through the new-message path, with its current
                    # text and edit_date. That path makes its own scope checks.
                    # backfill=True stores it quietly: the message is not new, and
                    # a reaction to an old message arrives as an edit too. It
                    # counts in edits_stored_as_new, or here when nothing was
                    # stored (LISTEN_NEW_MESSAGES off, out of scope, an error).
                    logger.debug("📝 Edit of a message not archived yet, storing it")
                    if not await on_new_message(event, backfill=True, received_at=received_at):
                        self.stats["edits_skipped"] += 1
                    return
                if outcome != "applied":
                    self.stats["edits_skipped"] += 1
                    logger.debug("📝 Edit skipped (%s)", outcome)
                    return

                self.stats["edits_applied"] += 1
                logger.debug("📝 Edit applied")

                # A tree still cut short whose text prefixes the archived one: the
                # archive kept its text and formatting (only the media changed), so
                # announce what is stored, and leave the viewer's formatting alone.
                kept_text = not whole and prior is not None and (prior.get("text") or "").startswith(new_text or "")
                if kept_text:
                    new_text = prior["text"]

                # Notify viewer of the update
                edit_frame = {
                    "chat_id": chat_id,
                    "message_id": message.id,
                    "new_text": new_text,
                    "edit_date": edit_date.isoformat() if edit_date else None,
                    "edit_hide": edit_hide,
                    # The edit may have changed only the formatting.
                    "entities": entities,
                }
                if kept_text:
                    del edit_frame["entities"]
                # The edit replaced the photo or file: the frame carries the
                # message's current media, in the new_message frame's nested
                # shape, so an open chat swaps it in at once. No key: the
                # media did not change, and the viewer keeps what it shows.
                if frame_media is not None:
                    edit_frame["media"] = {key: frame_media.get(key) for key in _FRAME_MEDIA_KEYS}
                await self._notify_update("edit", edit_frame)

                await self._fire_event_webhook(
                    "message_edited",
                    chat_id,
                    message_id=message.id,
                    sender_id=(prior or {}).get("sender_id") or message.sender_id,
                    sender_name=(prior or {}).get("sender_name"),
                    date=edit_date,
                    text=new_text,
                    new_text=new_text,
                    old_text=(prior or {}).get("text"),
                    media_type=self._get_media_type(message.media) if message.media else None,
                    is_outgoing=prior["is_outgoing"] if prior and "is_outgoing" in prior else message.out,
                )

            except Exception as e:
                self.stats["errors"] += 1
                logger.error(f"Error processing edit event: {safe_detail(e, e)}", exc_info=not is_data_error(e))

        @self.client.on(events.MessageDeleted)
        async def on_message_deleted(event: events.MessageDeleted.Event) -> None:
            """
            Handle message deletion events.

            Rate-limited: if too many deletions occur in a short time,
            further deletions are blocked to protect the backup.
            """
            self._last_update_at = datetime.now(UTC)
            # Check if deletions are enabled (DEFAULT: FALSE; opt-in mirror mode)
            if not self.config.listen_deletions:
                if event.deleted_ids:
                    self.stats["deletions_skipped"] += len(event.deleted_ids)
                    logger.debug(f"⏭️ Deletion skipped (LISTEN_DELETIONS=false): {len(event.deleted_ids)} messages")
                return

            # Ids the rate limiter refused in this event, logged together below.
            blocked_ids: list[int] = []
            try:
                # Note: event.chat_id might be None for some deletion events
                chat_id = event.chat_id
                if chat_id is not None:
                    chat_id = self._get_marked_id(chat_id)

                    if not self._should_process_chat(chat_id):
                        return

                # Process each deletion
                for msg_id in event.deleted_ids:
                    self.stats["deletions_received"] += 1

                    # If chat_id is unknown, resolve it from DB first
                    # Message IDs are only unique within a chat — skip ambiguous cases
                    effective_chat_id = chat_id
                    if effective_chat_id is None:
                        try:
                            resolved = await self.db.resolve_message_chat_id(msg_id, account_id=self.account_id)
                            if resolved is None:
                                logger.debug("⚠️ Deletion skipped (not found or ambiguous)")
                                continue

                            if not self._should_process_chat(resolved):
                                continue

                            # Apply rate limit like the normal path
                            allowed, reason = self._protector.check_operation(resolved, "deletion")
                            if not allowed:
                                self.stats["operations_discarded"] += 1
                                blocked_ids.append(msg_id)
                                continue

                            await self._apply_message_deletion(resolved, msg_id)
                            self.stats["deletions_applied"] += 1
                        except Exception as e:
                            self.stats["errors"] += 1
                            logger.warning(f"Could not apply deletion: {e}")
                        continue

                    if not self._should_process_chat(effective_chat_id):
                        continue

                    # Check rate limit before applying
                    allowed, reason = self._protector.check_operation(effective_chat_id, "deletion")

                    if not allowed:
                        self.stats["operations_discarded"] += 1
                        blocked_ids.append(msg_id)
                        continue

                    # Apply the deletion immediately
                    await self._apply_message_deletion(effective_chat_id, msg_id)
                    self.stats["deletions_applied"] += 1

            except Exception as e:
                self.stats["errors"] += 1
                logger.error(f"Error processing deletion event: {e}", exc_info=True)
            finally:
                if blocked_ids:
                    self._log_blocked_deletions(blocked_ids)

        async def on_new_message(
            event: events.NewMessage.Event, *, backfill: bool = False, received_at: datetime | None = None
        ) -> bool:
            """
            Handle new messages.

            If LISTEN_NEW_MESSAGES is enabled, saves messages to database in real-time.
            Otherwise, just tracks chat IDs for edits/deletions.

            on_message_edited also calls it, with its MessageEdited event (a
            NewMessage event subclass) and ``backfill=True``, for an edit of a
            message the archive has not stored yet. A back-fill stores the
            message exactly the same way but announces nothing: no NEW_MESSAGE
            notification (so no viewer row, Web Push or desktop alert for an old
            message) and no new_messages_* counts; it counts in
            edits_stored_as_new instead. The one exception is the message_new
            webhook of a message that is new after all, because its own handler
            is still running (see _new_messages_in_flight). It is registered
            below the definition, not by a decorator, so the name always holds this function.

            Returns True when the message row was written (Telethon ignores it;
            the edit handler counts with it).
            """
            self._last_update_at = datetime.now(UTC)
            received_at = received_at or self._last_update_at.replace(tzinfo=None)
            stored = False
            in_flight = None
            try:
                chat_id = self._get_marked_id(event.chat_id)

                is_user, is_group, is_channel = self._event_chat_type_hints(event)

                # Add to tracked chats if we should be backing up this chat
                if chat_id not in self._tracked_chat_ids:
                    if self._should_process_chat(chat_id, is_user=is_user, is_group=is_group, is_channel=is_channel):
                        self._tracked_chat_ids.add(chat_id)
                        logger.debug("Added chat to tracking list")

                # Skip if not in tracked chats
                if not self._should_process_chat(chat_id, is_user=is_user, is_group=is_group, is_channel=is_channel):
                    return

                # Save the message to database
                message = event.message

                # Extract topic ID early for filtering and message_data
                # v6.2.0: reply_to_top_id added for forum topic threading
                reply_to_top_id = extract_topic_id(message)

                # Skip messages in excluded forum topics
                if self.config.should_skip_topic(chat_id, reply_to_top_id):
                    logger.debug("⏭️ Skipping message in excluded topic")
                    return

                if not backfill:
                    self.stats["new_messages_received"] += 1

                # If LISTEN_NEW_MESSAGES is disabled, just track for edits/deletions
                if not self.config.listen_new_messages:
                    return

                message_key = (chat_id, message.id)
                if not backfill:
                    in_flight = message_key
                    self._new_messages_in_flight.add(in_flight)

                # Ensure chat exists in database (prevents FK violation for new chats)
                chat_entity = await event.get_chat()
                if chat_entity:
                    chat_data = {
                        "id": chat_id,
                        "type": self._get_chat_type(chat_entity),
                        "title": getattr(chat_entity, "title", None),
                        "username": getattr(chat_entity, "username", None),
                        "first_name": getattr(chat_entity, "first_name", None),
                        "last_name": getattr(chat_entity, "last_name", None),
                        "account_deleted": account_deleted(chat_entity),
                    }
                    await self.db.upsert_chat(chat_data, account_id=self.account_id)

                sender = message.sender
                if sender is None:
                    try:
                        sender = await call_with_flood_retry(
                            event.get_sender,
                            non_retryable=lambda _exc: True,
                        )
                    except Exception:
                        sender = None

                # Save sender information if available
                # sender_user is kept for the WS notify payload below (mirrors the API row's
                # flat first_name/last_name/username fields).
                sender_user = None
                if sender and isinstance(sender, User):
                    user_data = {
                        "id": sender.id,
                        "username": sender.username,
                        "first_name": sender.first_name,
                        "last_name": sender.last_name,
                        "phone": sender.phone,
                        "is_bot": sender.bot,
                        "account_deleted": account_deleted(sender),
                    }
                    await self.db.upsert_user(user_data)
                    sender_user = user_data

                whole = await complete_rich_message(self.client, message)
                # An anonymous group admin posts as the group, so the group is the sender (#862).
                sender_id, sender_name = archived_sender(message, chat_id, sender, chat_entity)
                message_data = {
                    "id": message.id,
                    "chat_id": chat_id,
                    "sender_id": sender_id,
                    "sender_name": sender_name,
                    "date": message.date,
                    "text": message_plain_text(message),
                    "reply_to_msg_id": message.reply_to_msg_id if hasattr(message, "reply_to_msg_id") else None,
                    "reply_to_top_id": reply_to_top_id,
                    "reply_to_text": None,
                    "forward_from_id": None,  # Will be filled by next backup if needed
                    "edit_date": message.edit_date,
                    "edit_hide": message_edit_hide(message),
                    "raw_data": {},
                    "is_outgoing": 1 if message.out else 0,
                    # The path named on any version this read writes.
                    "version_source": "listener",
                    # A tree still cut short: an archived text that starts with this one stays.
                    "text_may_be_truncated": not whole,
                }

                # Capture grouped_id for album detection (multiple photos/videos sent together)
                if message.grouped_id:
                    message_data["raw_data"]["grouped_id"] = str(message.grouped_id)

                # Capture-time web preview (mf7) — same shape as the sweep writes.
                webpage_preview = extract_webpage_preview(message.media)
                if webpage_preview is not None:
                    message_data["raw_data"]["webpage"] = webpage_preview

                # Metadata-only media (location, contact, poll, venue, live
                # location, ...): the same builder and raw_data key the sweep
                # uses, so the WebSocket frame below carries the card too.
                media_payload = extract_media_payload(message.media, seen_at=message_seen_at(message))
                if media_payload is not None:
                    payload_kind, payload = media_payload
                    message_data["raw_data"][payload_kind] = payload
                    if payload_kind == "poll":
                        # A later poll update that names only the poll finds this message.
                        self._remember_poll_message(payload, chat_id, message.id, reply_to_top_id)
                # Forward origin pointer: pure metadata off the event, no API
                # cost — the sweep writer captures the same key.
                forward_origin = extract_forward_origin(message)
                if forward_origin:
                    message_data["raw_data"]["forward_origin"] = forward_origin

                # Formatting entities — same contract as the sweep writer. An
                # empty list says "no formatting", so a later edit that only
                # adds some is an edit (an absent key reads as unknown).
                message_data["raw_data"]["entities"] = message_entities(message) or []

                # Rich Text Editor messages (#470): same raw_data key the sweep writes.
                rich_payload = message_rich_payload(message)
                if rich_payload is not None:
                    message_data["raw_data"]["rich_message"] = rich_payload

                # The signature of a channel post or of an anonymous group admin,
                # under the same raw_data key the sweep writes.
                post_author = getattr(message, "post_author", None)
                if isinstance(post_author, str) and post_author:
                    message_data["raw_data"]["post_author"] = post_author

                # v6.0.0: Detect media type for logging (download happens after message insert)
                media_type = self._capturable_media_type(message)

                # Held until the media row is written: an edit of this message
                # arriving meanwhile waits, and then finds the row (see
                # _message_media_lock).
                async with self._message_media_lock(chat_id, message.id):
                    # Insert the message FIRST (required for FK constraint on media table)
                    created = await self.db.insert_message(message_data, account_id=self.account_id)
                    stored = True
                    if backfill:
                        self.stats["edits_stored_as_new"] += 1
                    else:
                        self.stats["new_messages_saved"] += 1

                    # New messages can arrive already carrying reactions (fast reactors,
                    # forwarded content). Buffer them now that the row exists (#221).
                    # overwrite=False: the awaits above (insert_message etc.) opened a
                    # window in which the live reaction handler may have buffered a
                    # FRESHER snapshot for this message — our event-time capture must
                    # not clobber it (review finding, reproduced).
                    self._buffer_reaction_snapshot(chat_id, message, received_at, overwrite=False)

                    # Only for a row this insert created: Telegram can deliver a
                    # message twice (a restart replays up to a minute of updates),
                    # and one the backup stored first is not announced. Before the
                    # media download, which can take minutes, and inside the lock,
                    # so message_new always precedes the message_edited of an edit.
                    if created and (not backfill or message_key in self._new_messages_in_flight):
                        await self._fire_event_webhook(
                            "message_new",
                            chat_id,
                            message_id=message.id,
                            sender_id=sender_id,
                            sender_name=sender_name,
                            date=message.date,
                            text=message_data["text"],
                            media_type=self._get_media_type(message.media) if message.media else None,
                            is_outgoing=message_data["is_outgoing"],
                        )

                    # v6.0.0: Handle media - create Media record AFTER message exists
                    # ws_media mirrors the API row's nested media dict for the WS notify payload
                    # below; stays None when media wasn't downloaded/inserted (DB has no record then either).
                    ws_media = await self._store_message_media(message, chat_id, media_type) if media_type else None

                # Send real-time notification (enriched to mirror the API row shape so the
                # viewer can render sender name + media immediately instead of a bare row
                # until the next poll: flat user fields + nested media dict). message_data
                # itself is left untouched since it was already passed to db.insert_message.
                if self._notifier and not backfill:
                    ws_message = {
                        **message_data,
                        "first_name": sender_user["first_name"] if sender_user else None,
                        "last_name": sender_user["last_name"] if sender_user else None,
                        "username": sender_user["username"] if sender_user else None,
                        "media": ws_media,
                    }
                    await self._notifier.notify(
                        NotificationType.NEW_MESSAGE, chat_id, {"message": ws_message}, account_id=self.account_id
                    )

                # Log the new message (no chat_id/msg_id/text — PII)
                media_indicator = f" [{media_type}]" if media_type else ""
                if backfill:
                    logger.info(f"📩 Message stored from an edit{media_indicator}")
                else:
                    logger.info(f"📩 New message saved{media_indicator}")

            except Exception as e:
                self.stats["errors"] += 1
                # No exc_info: the traceback ends with the raw exception repr, so an
                # OSError would print the media path that describe_exception
                # just removed. Type and (where safe) message are kept.
                if is_data_error(e):
                    log_set_aside("message", chat_id, event.message.id, error_class(e), self.config)
                else:
                    logger.error(f"Error in new message handler: {describe_exception(e)}")
            finally:
                self._new_messages_in_flight.discard(in_flight)
            return stored

        self.client.on(events.NewMessage)(on_new_message)

        # ChatAction handler - tracks chat metadata changes
        @self.client.on(events.ChatAction)
        async def on_chat_action(event: events.ChatAction.Event) -> None:
            """
            Handle chat action events (photo changes, member joins/leaves, title changes).

            Only active if LISTEN_CHAT_ACTIONS is enabled.
            """
            self._last_update_at = datetime.now(UTC)
            if not self.config.listen_chat_actions:
                return

            try:
                chat_id = self._get_marked_id(event.chat_id)

                if not self._should_process_chat(chat_id):
                    return

                # Track stats
                if "chat_actions" not in self.stats:
                    self.stats["chat_actions"] = 0
                self.stats["chat_actions"] += 1

                # Only events built from a real service message carry a row we can
                # archive. Participant-sync builds (UpdateChatParticipantAdd/Delete,
                # UpdateChannelParticipant) and unpins pass a peer only, so
                # action_message is None. Writing a row here used to fabricate a
                # wall-clock-derived id that could collide with real message ids and
                # left ~2 phantom rows per join (#222); now we simply skip.
                msg = event.action_message
                if msg is None:
                    logger.debug("Chat action without service message - skipped")
                    return

                # Honor forum topic exclusions exactly like the new-message handler.
                topic_id = extract_topic_id(msg)
                if self.config.should_skip_topic(chat_id, topic_id):
                    logger.debug("⏭️ Skipping chat action in excluded topic")
                    return

                # Storage tag shared with the backfill sweep (chat_joined_by_link,
                # chat_edit_title, ...), derived from the MessageAction class name.
                action_type = service_action_type(msg.action)

                sender = getattr(msg, "sender", None)
                if sender is None:
                    get_sender = getattr(msg, "get_sender", None)
                    if callable(get_sender):
                        try:
                            sender = await call_with_flood_retry(
                                get_sender,
                                non_retryable=lambda _exc: True,
                            )
                        except Exception:
                            sender = None

                # Metadata classification (Telethon 1.43 ChatAction semantics):
                #   photo changed -> new_photo set AND photo is a Photo
                #   photo removed -> new_photo set AND photo is None
                #   title changed -> new_title set AND not a chat/channel creation
                photo_changed = bool(event.new_photo) and event.photo is not None
                photo_removed = bool(event.new_photo) and event.photo is None
                title_changed = event.new_title is not None and not event.created

                if photo_changed:
                    logger.info("📷 Chat photo changed")
                elif photo_removed:
                    logger.info("📷 Chat photo removed")
                elif title_changed:
                    logger.info("📝 Chat title changed")
                elif event.user_joined:
                    logger.debug("👤 User joined")
                elif event.user_added:
                    logger.debug("👤 User added")
                elif event.user_left:
                    logger.debug("👤 User left")
                elif event.user_kicked:
                    logger.debug("👤 User kicked")

                # Resolve the display name of the affected user (the subject of the
                # service sentence) when the event names one.
                actor_name = None
                if hasattr(event, "user_id") and event.user_id:
                    try:
                        actor = await call_with_flood_retry(self.client.get_entity, event.user_id)
                        actor_name = getattr(actor, "first_name", "") or getattr(actor, "title", "")
                        if hasattr(actor, "last_name") and actor.last_name:
                            actor_name += f" {actor.last_name}"
                    except Exception as e:
                        actor_name = None
                        logger.debug("Actor name lookup failed: %s", type(e).__name__)

                service_text = service_message_text(
                    msg.action,
                    actor_name=actor_name,
                    affected_left=bool(event.user_left),
                    affected_joined_self=bool(event.user_joined),
                )

                # Persist with the REAL Telegram id/date so this row upserts cleanly
                # against the same id a later sweep re-scans. events.NewMessage skips
                # MessageService, so this handler is the only real-time source of
                # service rows. raw_data mirrors the sweep shape (service_type /
                # action_type / new_title).
                # An anonymous group admin acts as the group (#862).
                sender_id, sender_name = archived_sender(msg, chat_id, sender)
                message_data = {
                    "id": msg.id,
                    "chat_id": chat_id,
                    "sender_id": sender_id,
                    "sender_name": sender_name,
                    "date": msg.date,
                    "text": service_text or "",
                    "reply_to_msg_id": msg.reply_to_msg_id,
                    "reply_to_top_id": topic_id,
                    "reply_to_text": None,
                    "forward_from_id": None,
                    "edit_date": None,
                    "raw_data": {
                        "service_type": "service",
                        "action_type": action_type,
                    },
                    "is_outgoing": 1 if msg.out else 0,
                }
                if event.new_title is not None:
                    message_data["raw_data"]["new_title"] = event.new_title

                # No message_new webhook: a join, a pin or a title change is not a
                # message someone sent, and a busy group would flood the target.
                await self.db.insert_message(message_data, account_id=self.account_id)
                logger.info("📌 Service message saved")

                # Refresh cached chat metadata on a photo or title change. A photo
                # add/swap also re-downloads the avatar; a removal only updates the
                # row (there is no new avatar to fetch).
                if photo_changed or photo_removed or title_changed:
                    try:
                        entity = await call_with_flood_retry(self.client.get_entity, chat_id)
                        if entity:
                            chat_data = {
                                "id": chat_id,
                                # _get_chat_type, not hasattr(entity, "broadcast"):
                                # Telethon's Channel always CARRIES broadcast (False
                                # on a megagroup), so the hasattr test relabelled
                                # every supergroup as a broadcast channel and folder
                                # sync then filed it under the wrong folder flag.
                                "type": self._get_chat_type(entity),
                                "title": getattr(entity, "title", None),
                                "username": getattr(entity, "username", None),
                                # Fresh entity, so record the photo this account
                                # now sees (None on removal) right away.
                                "avatar_photo_id": avatar_photo_id(entity),
                                "account_deleted": account_deleted(entity),
                            }
                            await self.db.upsert_chat(chat_data, account_id=self.account_id)
                            logger.info("✅ Chat metadata updated")

                            if photo_changed:
                                await self._download_avatar(entity, chat_id)
                    except Exception as e:
                        logger.warning(f"Failed to update chat metadata: {type(e).__name__}")

            except Exception as e:
                self.stats["errors"] += 1
                logger.error(f"Error in chat action handler: {safe_detail(e, e)}", exc_info=not is_data_error(e))

        # Note: Album handling removed - NewMessage handler captures grouped_id for album grouping
        # The viewer groups messages by grouped_id automatically

        # Pin/Unpin handler - tracks pinned message changes
        @self.client.on(events.Raw(types=[UpdatePinnedMessages, UpdatePinnedChannelMessages]))
        async def on_pinned_messages(event) -> None:
            """
            Handle pin/unpin events for messages.

            This catches when messages are pinned or unpinned in real-time
            and updates the is_pinned field in the database.
            """
            self._last_update_at = datetime.now(UTC)
            try:
                # Get chat ID based on the update type
                if isinstance(event, UpdatePinnedChannelMessages):
                    # For channels: channel_id needs -100 prefix
                    chat_id = -1000000000000 - event.channel_id
                    pinned_messages = event.messages  # List of message IDs that are pinned
                    is_pinning = event.pinned  # True if pinning, False if unpinning
                elif isinstance(event, UpdatePinnedMessages):
                    # For groups/private chats: get peer ID
                    peer = event.peer
                    if hasattr(peer, "user_id"):
                        chat_id = peer.user_id
                    elif hasattr(peer, "chat_id"):
                        chat_id = -peer.chat_id
                    elif hasattr(peer, "channel_id"):
                        chat_id = -1000000000000 - peer.channel_id
                    else:
                        return
                    pinned_messages = event.messages
                    is_pinning = event.pinned
                else:
                    return

                if not self._should_process_chat(chat_id):
                    return

                # Track stats
                if "pins" not in self.stats:
                    self.stats["pins"] = 0
                self.stats["pins"] += len(pinned_messages)

                # Update each message's pinned status
                for msg_id in pinned_messages:
                    await self.db.update_message_pinned(chat_id, msg_id, is_pinning, account_id=self.account_id)

                action = "📌 Pinned" if is_pinning else "📌 Unpinned"
                logger.info(f"{action}: {len(pinned_messages)} message(s)")

                # Notify viewer of the update
                await self._notify_update(
                    "pin", {"chat_id": chat_id, "message_ids": pinned_messages, "pinned": is_pinning}
                )

            except Exception as e:
                self.stats["errors"] += 1
                logger.error(f"Error in pin handler: {e}", exc_info=True)

        @self.client.on(events.Raw(types=[UpdateMessageReactions]))
        async def on_message_reactions(event) -> None:
            """Handle real-time reaction changes (#219, LISTEN_REACTIONS, on by default since 9.2.0).

            UpdateMessageReactions carries the FULL current aggregate snapshot with
            no gap recovery (best-effort). We coalesce bursts per message via the
            debounce buffer and reconcile the latest snapshot; the scheduled sweep
            remains the backstop. PII: never log chat/message/user ids or emoji.
            """
            self._last_update_at = datetime.now(UTC)
            if not self.config.listen_reactions:
                return
            try:
                chat_id = self._get_marked_id(event.peer)
                if not self._should_process_chat(chat_id):
                    return
                # Forum topic filtering: reactions carry top_msg_id (the topic id)
                # rather than a full message, so use it directly.
                if self.config.should_skip_topic(chat_id, getattr(event, "top_msg_id", None)):
                    return

                reactions_obj = getattr(event, "reactions", None)
                if getattr(reactions_obj, "min", False):
                    # A min payload is partial (Telegram may leave out this
                    # account's own reaction), so reconciling it could tombstone
                    # a reaction nobody took back. Same rule as the other paths.
                    return
                observed = extract_reactions(reactions_obj)
                if observed is None:
                    # Extraction failed (unexpected shape) — skip rather than buffer
                    # an empty snapshot that would tombstone valid reactions.
                    return
                self.stats["reactions_received"] += 1
                # Latest full snapshot wins; the timed flush reconciles + broadcasts.
                self._reaction_pending[(chat_id, event.msg_id)] = _ReactionSnapshot(
                    observed, self._last_update_at.replace(tzinfo=None)
                )
            except Exception as e:
                self.stats["errors"] += 1
                logger.error(f"Error in reaction handler: {type(e).__name__}")

        @self.client.on(events.Raw(types=[UpdateMessagePoll]))
        async def on_message_poll(event) -> None:
            """A poll's votes changed (UpdateMessagePoll), under LISTEN_EDITS.

            The update may carry the results alone. When it names the message
            (``peer`` and ``msg_id``), that message is the one; otherwise it
            names only the poll, and every archived message of this account
            holding the poll is. Each gets a snapshot row when the state
            differs from the newest kept. A poll's closing reaches
            on_message_edited as well. PII: never log ids, questions or answers.
            """
            self._last_update_at = datetime.now(UTC)
            if not self.config.listen_edits:
                return
            try:
                poll_id = getattr(event, "poll_id", None)
                state = extract_poll_state(getattr(event, "poll", None), getattr(event, "results", None))
                if state.get("results") is None and "answers" not in state:
                    return
                peer = getattr(event, "peer", None)
                msg_id = getattr(event, "msg_id", None)
                if peer is not None and msg_id is not None:
                    targets = [(self._get_marked_id(peer), msg_id, getattr(event, "top_msg_id", None))]
                elif poll_id is not None:
                    targets = await self._archived_poll_messages(poll_id)
                else:
                    return
                # The same scope as an edit: the chat, and the forum topic in
                # SKIP_TOPIC_IDS, whichever way the update named the message.
                for chat_id, message_id, topic_id in targets:
                    if not self._should_process_chat(chat_id) or self.config.should_skip_topic(chat_id, topic_id):
                        continue
                    await self._keep_snapshots(chat_id, message_id, {"poll": state})
            except Exception as e:
                self.stats["errors"] += 1
                logger.error(f"Error in poll update handler: {type(e).__name__}")

        # Paired with _remove_handlers() in stop(); keep both lists in step.
        self._registered_handlers = [
            on_message_edited,
            on_message_deleted,
            on_new_message,
            on_chat_action,
            on_pinned_messages,
            on_message_reactions,
            on_message_poll,
        ]

    def _remove_handlers(self) -> None:
        """Detach this listener's handlers from the (possibly shared) client."""
        if not self.client:
            self._registered_handlers = []
            return
        for callback in self._registered_handlers:
            try:
                self.client.remove_event_handler(callback)
            except Exception as e:
                logger.debug(f"Could not remove event handler: {type(e).__name__}")
        self._registered_handlers = []

    async def _heartbeat_loop(self) -> None:
        """Stamp ``listener_heartbeat`` every 30 seconds while the listener runs.

        The viewer and ``telegram-archive status`` count a listener as running
        only while this stamp is fresh (status.py ``listener_is_running``).
        ``listener_active_since`` is cleared on a clean stop only, so without
        the stamp a killed container or a power cut read as a running listener.
        Owned by the listener, so the scheduler and the standalone mode both
        keep it. One small write every 30 seconds, no content, plus the
        listener state of ``_write_listener_state`` when it changed.
        """
        while True:
            await self._write_listener_state(heartbeat=True)
            await asyncio.sleep(LISTENER_HEARTBEAT_SECONDS)

    async def _write_listener_state(self, *, heartbeat: bool) -> None:
        """Write the heartbeat and whatever listener state changed since the last write.

        ``listener_last_update`` is when a handler last ran, ``listener_deletions_blocked``
        how many deletions the rate limiter refused since this listener started,
        and ``listener_last_rate_limit`` when it last tripped. status.py reads
        them for ``telegram-archive status`` and ``GET /api/status``. A value is
        written only when it changed, so an idle listener writes the heartbeat
        alone, and a failed write is retried at the next beat.
        """
        values: dict[str, str] = {}
        if self._last_update_at is not None:
            values["listener_last_update"] = self._last_update_at.isoformat()
        values["listener_deletions_blocked"] = str(self._protector.stats["operations_blocked"])
        if self._protector.last_trip_at is not None:
            values["listener_last_rate_limit"] = self._protector.last_trip_at.isoformat()
        if heartbeat:
            values["listener_heartbeat"] = datetime.now(UTC).isoformat()
        for name, value in values.items():
            if name != "listener_heartbeat" and self._written_state.get(name) == value:
                continue
            try:
                await asyncio.wait_for(
                    self.db.set_metadata(account_metadata_key(name, self.account_id), value), timeout=10
                )
                self._written_state[name] = value
            except Exception as e:
                # Debug only: a database outage already logs elsewhere, and this
                # runs every 30 seconds.
                logger.debug(f"Could not write the listener state: {type(e).__name__}")

    async def _fetch_new_custom_emoji(self) -> dict | None:
        """Fetch the files of custom emoji noted since the last run and never tried.

        Without this a custom emoji first seen live stays a placeholder until
        the next scheduled run, a day later on the default schedule. Skipped
        while a backup run is in progress (that run fetches them) and when the
        media folder is not visibly there. Only ids never tried: retries stay
        with the backup runs. Counts only in the log, never raises.
        """
        try:
            media_root = visible_media_root(self.config.media_path)
            if media_root is None or self.client is None:
                return None
            if await self.db.get_metadata("backup_in_progress") == "1":
                return None
            counts = await fetch_custom_emoji(
                self.client,
                self.db,
                media_root,
                call=call_with_flood_retry,
                limit=CUSTOM_EMOJI_BATCH,
                fresh_only=True,
            )
        except Exception as e:
            logger.debug(f"Custom emoji fetch skipped: {type(e).__name__}")
            return None
        if counts["saved"] or counts["failed"] or counts["flood_wait_seconds"]:
            logger.info(
                f"Custom emoji: {counts['saved']} saved, {counts['unavailable']} unavailable, "
                f"{counts['failed']} failed, {counts['deferred']} deferred"
            )
        return counts

    async def _custom_emoji_loop(self) -> None:
        """Run ``_fetch_new_custom_emoji`` every LISTENER_CUSTOM_EMOJI_SECONDS while the listener runs."""
        while True:
            await asyncio.sleep(LISTENER_CUSTOM_EMOJI_SECONDS)
            await self._fetch_new_custom_emoji()

    async def run(self) -> None:
        """
        Run the listener until stopped.

        Operations are applied immediately with rate limiting:
        - Normal usage (few deletions) → applied instantly
        - Mass operations → blocked after threshold
        """
        self._running = True
        self.stats["start_time"] = datetime.now()

        # Start the rate limiter
        self._protector.start()

        # Start the reaction debounce flusher (#219) when reactions are enabled.
        if self.config.listen_reactions:
            self._reaction_flush_task = asyncio.create_task(self._reaction_flush_loop())

        # Write listener status to database (for viewer to display)
        try:
            await self.db.set_metadata(
                account_metadata_key("listener_active_since", self.account_id), datetime.now().isoformat()
            )
            # The blocked-deletion count is per listener start; the heartbeat
            # writes it again only when it changes.
            await self.db.set_metadata(account_metadata_key("listener_deletions_blocked", self.account_id), "0")
            self._written_state["listener_deletions_blocked"] = "0"
        except Exception as e:
            logger.warning(f"Could not write listener status to DB: {e}")
        self._heartbeat_task = asyncio.create_task(self._heartbeat_loop())
        self._custom_emoji_task = asyncio.create_task(self._custom_emoji_loop())

        logger.info("=" * 70)
        logger.info("🎧 Real-time listener started with RATE LIMITING")
        logger.info(f"   Max {self._protector.threshold} deletions per {self._protector.window_seconds}s per chat")
        logger.info("   Normal usage works instantly, mass deletions blocked")
        logger.info("=" * 70)

        try:
            # Keep running until disconnected or stopped
            await self.client.run_until_disconnected()
        except asyncio.CancelledError:
            logger.info("Listener cancelled")
        finally:
            self._running = False
            if self._heartbeat_task:
                self._heartbeat_task.cancel()
                try:
                    await self._heartbeat_task
                except asyncio.CancelledError:
                    pass
                self._heartbeat_task = None
            # Keep the counts and the last update of the final seconds. One
            # overall bound, so a database outage at shutdown cannot hold up
            # clearing listener_active_since or a watchdog restart.
            try:
                await asyncio.wait_for(self._write_listener_state(heartbeat=False), timeout=10)
            except Exception:
                pass
            if self._custom_emoji_task:
                self._custom_emoji_task.cancel()
                try:
                    await self._custom_emoji_task
                except asyncio.CancelledError:
                    pass
                self._custom_emoji_task = None
            # Clear listener status when stopped
            try:
                await self.db.set_metadata(account_metadata_key("listener_active_since", self.account_id), "")
            except Exception:
                pass

            # Stop the reaction flusher and drain any buffered snapshots so a
            # reaction observed just before shutdown is not lost (#219).
            if self._reaction_flush_task:
                self._reaction_flush_task.cancel()
                try:
                    await self._reaction_flush_task
                except asyncio.CancelledError:
                    pass
            try:
                await self._flush_reactions()
            except Exception as e:
                logger.debug(f"Final reaction flush failed: {type(e).__name__}")

            # Cancel in-flight event webhooks: fire-and-forget semantics mean
            # shutdown never waits out delivery retries (#336).
            try:
                await self._event_webhook.aclose()
            except Exception as e:
                logger.debug(f"Event webhook close failed: {type(e).__name__}")

            # Same for immediate transcriptions: a cancelled one leaves its row
            # queued, and the next drain resubmits it.
            for task in list(self._transcription_tasks):
                task.cancel()
            if self._transcription_tasks:
                await asyncio.gather(*self._transcription_tasks, return_exceptions=True)
            self._transcription_tasks.clear()

            # Stop the protector
            await self._protector.stop()

            await self._log_stats()

    def _enqueue_transcription(self, media_row: dict[str, Any]) -> None:
        """Transcribe a just-downloaded media with sound now, not at the next drain.

        The same function the drain calls, run as a retained task so the
        handler never waits on the server. Only for the configured types and
        only with a server configured; the drain covers everything else.
        """
        if getattr(self.config, "transcription_enabled", False) is not True:
            return
        types = getattr(self.config, "transcription_types", None)
        if not isinstance(types, (set, frozenset)) or not is_transcribable(
            media_row.get("type"), media_row.get("mime_type"), types
        ):
            return
        url = getattr(self.config, "transcription_url", None)
        if not isinstance(url, str) or not url:
            return
        task = asyncio.create_task(self._transcribe_now(media_row))
        self._transcription_tasks.add(task)
        task.add_done_callback(self._transcription_tasks.discard)

    async def _transcribe_now(self, media_row: dict[str, Any]) -> None:
        try:
            await transcribe_media(self.config, self.db, media_row, account_id=self.account_id, notifier=self._notifier)
        except Exception as e:
            logger.warning(f"Immediate transcription failed: {describe_exception(e)}")

    async def stop(self) -> None:
        """
        Stop the listener gracefully.

        Only disconnects if we own the client (created it ourselves).
        Shared clients are managed by the connection owner.

        Note: Telethon has a known issue (LonamiWebs/Telethon#782) where internal
        tasks may not be cancelled cleanly, causing asyncio warnings. These are
        harmless and don't affect functionality.
        """
        logger.info("Stopping listener...")
        self._running = False

        # Detach handlers first: a shared client outlives this listener, and a
        # stopped listener must stop receiving events.
        self._remove_handlers()

        # Only disconnect if we own the client
        if self.client and self._owns_client and self.client.is_connected():
            try:
                await self.client.disconnect()
                # Small delay to allow internal task cleanup
                await asyncio.sleep(0.5)
            except Exception as e:
                logger.debug(f"Listener disconnect cleanup: {e}")

        await self._log_stats()
        logger.info("Listener stopped")

    async def _log_stats(self) -> None:
        """Log listener and protection statistics."""
        if self.stats["start_time"]:
            uptime = datetime.now() - self.stats["start_time"]
            protector_stats = self._protector.get_stats()

            logger.info("=" * 70)
            logger.info("📊 Listener Statistics")
            logger.info(f"   Uptime: {uptime}")
            logger.info("")
            logger.info("   📝 Edits:")
            logger.info(f"      Received: {self.stats['edits_received']}")
            logger.info(f"      Applied:  {self.stats['edits_applied']}")
            logger.info(f"      Skipped:  {self.stats['edits_skipped']}")
            logger.info(f"      Stored as new messages: {self.stats['edits_stored_as_new']}")
            logger.info("")
            logger.info("   🗑️ Deletions:")
            logger.info(f"      Received: {self.stats['deletions_received']}")
            logger.info(f"      Applied:  {self.stats['deletions_applied']}")
            if self.stats["deletions_skipped"]:
                logger.info(f"      Skipped (LISTEN_DELETIONS=false): {self.stats['deletions_skipped']}")
            logger.info("")
            logger.info("   📩 New Messages:")
            logger.info(f"      Received: {self.stats['new_messages_received']}")
            logger.info(f"      Saved:    {self.stats['new_messages_saved']}")
            logger.info("")
            logger.info("   🛡️ Protection:")
            logger.info(f"      Rate limits triggered: {protector_stats['rate_limits_triggered']}")
            logger.info(f"      Deletions blocked (not applied): {protector_stats['operations_blocked']}")
            logger.info(f"      Chats rate-limited: {protector_stats['chats_rate_limited']}")

            if self.stats["errors"]:
                logger.warning(f"   ⚠️ Errors: {self.stats['errors']}")

            # Show currently blocked chats
            blocked = self._protector.get_blocked_chats()
            if blocked:
                logger.warning("")
                logger.warning(f"   🚫 Currently blocked chats: {len(blocked)}")
                for _chat_id, (reason, discarded) in blocked.items():
                    logger.warning(f"      {discarded} deletions discarded - {reason}")

            logger.info("=" * 70)

    async def close(self) -> None:
        """Clean up resources."""
        await self.stop()
        if self.db:
            await self.db.close()


async def run_listener(config: Config) -> None:
    """
    Run the real-time listener as a standalone process — one listener per
    configured account, each registered on its own client.

    Args:
        config: Configuration object
    """

    def account_row_resolver(account: AccountConfig):
        # Same contract as telegram_backup's resolver: the accounts row is
        # keyed on the Telegram user id, so it can only be resolved once this
        # account's own client is authorized; connect() awaits this before any
        # event handler is registered.
        async def resolve(client: TelegramClient, db: DatabaseAdapter) -> int:
            me = await client.get_me()
            return await db.ensure_account(telegram_user_id=me.id, env_index=account.index, label=account.label)

        return resolve

    listeners: list[TelegramListener] = []
    connected: list[TelegramListener] = []
    failed = 0
    try:
        for account in config.accounts:
            try:
                listener = await TelegramListener.create(
                    config, account=account, account_resolver=account_row_resolver(account)
                )
                listeners.append(listener)
                await listener.connect()
                connected.append(listener)
            except Exception as e:
                # One broken account must not silence the other accounts'
                # listeners — but with a single account there is nothing to
                # shield, so keep the pre-8.0 behavior of letting the failure
                # propagate to main().
                if len(config.accounts) == 1:
                    raise
                # Type name only: exception text can carry the phone (#272).
                failed += 1
                logger.error(f"account {account.index} failed: {type(e).__name__}")
        if failed and not connected:
            raise RuntimeError(f"all {failed} configured accounts failed to start a listener")
        if len(connected) == 1:
            await connected[0].run()
        elif connected:
            await asyncio.gather(*(listener.run() for listener in connected))
    except KeyboardInterrupt:
        logger.info("Keyboard interrupt received")
    finally:
        for listener in listeners:
            await listener.close()


async def main() -> None:
    """Main entry point for standalone listener mode."""
    from .config import Config, setup_logging

    try:
        config = Config()
        setup_logging(config)
        from .session_lock import hold_session_locks_or_exit

        hold_session_locks_or_exit(account.session_path for account in config.accounts)
        config.log_summary()
        config.log_listener_summary()

        logger.info("=" * 60)
        logger.info("Telegram Archive - Real-time Listener")
        logger.info("=" * 60)
        logger.info("This mode catches message edits and deletions in real-time")
        logger.info("It holds the session folder, so no other process can use it while it runs")
        logger.info("For backups and live updates together, run the schedule command instead")
        logger.info("=" * 60)

        await run_listener(config)

    except ValueError as e:
        logger.error(f"Configuration error: {e}")
        raise
    except Exception as e:
        logger.error(f"Fatal error: {e}", exc_info=True)
        raise


if __name__ == "__main__":
    asyncio.run(main())
