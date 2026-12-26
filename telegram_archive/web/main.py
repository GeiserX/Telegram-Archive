"""
Web viewer for Telegram Backup.

FastAPI application providing a web interface to browse backed-up messages.
v3.0: Async database operations with SQLAlchemy.
v5.0: WebSocket support for real-time updates and notifications.
"""

import asyncio
import hashlib
import json
import logging
import math
import os
import platform
import re
import secrets
import shlex
import time
import traceback
from collections.abc import AsyncGenerator, Callable, Iterable
from contextlib import asynccontextmanager
from dataclasses import dataclass, field
from datetime import UTC, datetime, timedelta
from email.utils import parsedate_to_datetime
from pathlib import Path
from typing import TYPE_CHECKING, Annotated, Any
from urllib.parse import quote, urlparse
from zoneinfo import ZoneInfo, ZoneInfoNotFoundError

from fastapi import Cookie, Depends, FastAPI, HTTPException, Query, Request, WebSocket, WebSocketDisconnect
from fastapi.middleware.cors import CORSMiddleware
from fastapi.responses import (
    FileResponse,
    HTMLResponse,
    JSONResponse,
    RedirectResponse,
    Response,
    StreamingResponse,
)
from fastapi.staticfiles import StaticFiles
from sqlalchemy.exc import DBAPIError, OperationalError
from starlette.datastructures import Headers
from starlette.types import ASGIApp, Message, Receive, Scope, Send

from ..config import Config
from ..db import DatabaseAdapter, close_database, get_db_manager, init_database
from ..db.adapter import (
    LEGACY_CHAT_COUNTS_KEY,
    PER_ACCOUNT_CHAT_COUNTS_KEY,
    PER_ACCOUNT_CHAT_MEDIA_BYTES_KEY,
    PER_ACCOUNT_CHAT_MEDIA_COUNTS_KEY,
    ChatScope,
    SenderSource,
    parse_account_chat_stats_key,
    parse_entitlement_column,
    sender_source_for,
)
from ..db.models import PRIVATE_CHAT_TYPE, TRANSCRIPT_OPEN_STATUSES
from ..message_utils import (
    CUSTOM_EMOJI_DIR,
    CUSTOM_EMOJI_FILE_RE,
    METADATA_ONLY_MEDIA_TYPES,
    describe_exception,
    is_map_preview_name,
    media_display_filename,
    resolve_sender_display_name,
    utcnow_naive,
)
from ..realtime import RealtimeListener, resolve_internal_push_secret
from ..status import collect_status, listener_states
from ..transcription_contract import (
    apply_job_outcome,
    event_data,
    is_transcribable,
    real_speaker_label,
    verify_webhook,
    webhook_key,
)
from . import chat_export, oidc
from .media_utils import THUMBNAIL_EXTENSIONS, media_relative_path, resolve_media_file

if TYPE_CHECKING:
    from .push import PushNotificationManager

# Register MIME types for audio files (required for StaticFiles to serve with correct Content-Type)
import mimetypes

mimetypes.add_type("audio/ogg", ".ogg")
mimetypes.add_type("audio/opus", ".opus")
mimetypes.add_type("audio/mpeg", ".mp3")
mimetypes.add_type("audio/wav", ".wav")
mimetypes.add_type("audio/flac", ".flac")
mimetypes.add_type("audio/x-m4a", ".m4a")
mimetypes.add_type("video/mp4", ".mp4")
mimetypes.add_type("video/webm", ".webm")
mimetypes.add_type("image/webp", ".webp")
# An animated sticker: gzip-compressed Lottie JSON. The viewer image has no
# Telethon, which registers the same type at import, so it is named here.
mimetypes.add_type("application/x-tgsticker", ".tgs")


@dataclass(frozen=True)
class ConnectionIdentity:
    """A socket's revocation coordinates: how a revoking path finds it again.

    The UserContext a socket carries is a SNAPSHOT of the grant it was admitted
    with, so it can never answer "is this principal still allowed in?". These
    three fields can: the session that admitted the socket, the principal that
    owns it, and the share token that minted the session (token sessions only).
    Proxy-header and anonymous sockets carry a username and nothing else.
    """

    username: str
    session_key: str | None = None
    source_token_id: int | None = None


# The viewer is documented as internet-exposed (behind a reverse proxy). A
# single client must not be able to grow server state without bound: sockets
# are capped globally (a per-IP cap would misfire behind a proxy, where every
# client arrives from the proxy's address) and each socket's subscription set
# is capped (a live SPA follows one or two chats; 16 is generous).
MAX_WS_CONNECTIONS = int(os.environ.get("MAX_WS_CONNECTIONS", "200"))
MAX_WS_SUBSCRIPTIONS_PER_CONNECTION = int(os.environ.get("MAX_WS_SUBSCRIPTIONS_PER_CONNECTION", "16"))


# WebSocket Connection Manager for real-time updates
class ConnectionManager:
    """Manages WebSocket connections for real-time updates.

    Phase 4: subscriptions are keyed by the chat's opaque ref, and each socket
    carries the UserContext it authenticated with. Entitlement for a subscribe
    is enforced by the endpoint through the SAME resolver the HTTP routes use;
    broadcast_to_chat re-checks the chat against the socket's context so a frame
    can never outrun the grant it rode in on.

    A socket also carries its ConnectionIdentity, which is what makes revocation
    reach it: the grant snapshot cannot notice that its principal was logged
    out, disabled, deleted, revoked or expired, so close_for() closes the socket
    from the outside when any of those happen.
    """

    def __init__(self):
        self.active_connections: dict[WebSocket, set[str]] = {}
        self._contexts: dict[WebSocket, UserContext] = {}
        self._identities: dict[WebSocket, ConnectionIdentity] = {}

    async def connect(
        self, websocket: WebSocket, user: UserContext, identity: ConnectionIdentity | None = None
    ) -> bool:
        if len(self.active_connections) >= MAX_WS_CONNECTIONS:
            # 1013 = Try Again Later. Accepted then closed so the client gets a
            # real close code instead of an opaque handshake failure.
            await websocket.accept()
            await websocket.close(code=1013, reason="Too many connections")
            logger.warning(f"WebSocket refused: connection cap reached ({MAX_WS_CONNECTIONS})")
            return False
        # Reserve the slot BEFORE the first await: between the cap check above
        # and these registrations there is no suspension point, so concurrent
        # connection tasks cannot all pass the check and register after
        # accept() suspends — the cap would be advisory otherwise.
        self.active_connections[websocket] = set()
        self._contexts[websocket] = user
        self._identities[websocket] = identity or ConnectionIdentity(username=user.username)
        try:
            await websocket.accept()
        except BaseException:
            self.disconnect(websocket)
            raise
        logger.info(f"WebSocket connected. Total connections: {len(self.active_connections)}")
        return True

    def disconnect(self, websocket: WebSocket):
        self.active_connections.pop(websocket, None)
        self._contexts.pop(websocket, None)
        self._identities.pop(websocket, None)
        logger.info(f"WebSocket disconnected. Total connections: {len(self.active_connections)}")

    async def close_for(
        self,
        *,
        username: str | None = None,
        session_keys: Iterable[str] | None = None,
        source_token_id: int | None = None,
    ) -> int:
        """Close every socket held by a revoked principal. Returns how many.

        A socket matches when ANY supplied coordinate matches its identity —
        each caller passes exactly the coordinate it is revoking (one session
        key on logout and on expiry, a username on viewer disable/delete, a
        token id on share-token revoke). 4001 is the same code the upgrade
        path already closes with when a socket cannot be tied to a live
        principal, so a client sees one "you are no longer authenticated"
        signal however the grant ended.
        """
        keys = set(session_keys) if session_keys is not None else set()
        revoked = [
            websocket
            for websocket, identity in self._identities.items()
            if (username is not None and identity.username == username)
            or (identity.session_key is not None and identity.session_key in keys)
            or (source_token_id is not None and identity.source_token_id == source_token_id)
        ]
        for websocket in revoked:
            # Drop the socket's state BEFORE awaiting the close: a broadcast
            # landing in another task while the close frame is in flight must
            # not find a revoked socket still subscribed.
            self.disconnect(websocket)
            try:
                await websocket.close(code=4001, reason="Session revoked")
            except Exception as e:
                # Already-closing sockets raise here; the state is gone either way.
                logger.debug(f"Closing a revoked websocket raised {type(e).__name__}")
        if revoked:
            logger.info(f"Closed {len(revoked)} websocket(s) for a revoked principal")
        return len(revoked)

    def subscribe(self, websocket: WebSocket, chat_ref: str) -> bool:
        """Record a subscription for an already-authorized chat ref.

        Bounded per connection: re-subscribing an existing ref stays free, a
        NEW ref past the cap is refused — otherwise one socket looping over
        distinct refs grows this set (and every broadcast's work) without
        limit.
        """
        subs = self.active_connections.get(websocket)
        if subs is None:
            return False
        if chat_ref not in subs and len(subs) >= MAX_WS_SUBSCRIPTIONS_PER_CONNECTION:
            return False
        subs.add(chat_ref)
        return True

    def unsubscribe(self, websocket: WebSocket, chat_ref: str):
        """Unsubscribe a connection from a specific chat."""
        if websocket in self.active_connections:
            self.active_connections[websocket].discard(chat_ref)

    async def broadcast_to_chat(self, chat: dict, message: dict, no_download_message: dict | None = None):
        """Broadcast a message to every connection subscribed AND entitled to ``chat``.

        ``chat`` is the resolved chat row (id, account_id, ref); ``message`` is
        the ref-addressed frame to deliver. ``no_download_message``, when given,
        is the same frame for a login whose downloads are off (no media URL or
        path), as the messages API answers it.
        """
        disconnected = []
        # Snapshot first: send_json suspends, and a connect/disconnect landing in
        # another task during that await mutates active_connections. Iterating it
        # live raises RuntimeError at the `for`, which aborts the whole broadcast
        # and silently drops the event for every client not yet reached.
        for websocket, subscribed_refs in list(self.active_connections.items()):
            if chat["ref"] not in subscribed_refs:
                continue
            user = self._contexts.get(websocket)
            if user is None or not _chat_visible(user, chat):
                continue
            frame = no_download_message if no_download_message is not None and user.no_download else message
            try:
                await websocket.send_json(frame)
            except Exception as e:
                logger.warning(f"Failed to send to websocket: {e}")
                disconnected.append(websocket)

        # Clean up disconnected sockets
        for ws in disconnected:
            self.disconnect(ws)

    async def broadcast_to_all(self, message: dict):
        """Broadcast a message to all connected clients."""
        disconnected = []
        # Same snapshot rule as broadcast_to_chat: the dict can change under us.
        for websocket in list(self.active_connections):
            try:
                await websocket.send_json(message)
            except Exception as e:
                logger.warning(f"Failed to send to websocket: {e}")
                disconnected.append(websocket)

        for ws in disconnected:
            self.disconnect(ws)


# Global connection manager
ws_manager = ConnectionManager()

# Configure logging
logging.basicConfig(format="%(asctime)s - %(name)s - %(levelname)s - %(message)s", level=logging.INFO)
logger = logging.getLogger(__name__)

# Initialize config
# Wrap construction so an invalid env value (e.g. a bad DELETION_MODE) surfaces a
# clear message instead of an opaque ASGI import-time traceback / crash-loop.
try:
    config = Config()
except ValueError as e:
    logger.error(f"Configuration error: {e}")
    raise
config.log_summary()

# Global database adapter (initialized on startup)
db: DatabaseAdapter | None = None


async def _normalize_display_chat_ids():
    """
    Normalize DISPLAY_CHAT_IDS to use marked format.

    If a positive ID doesn't exist in DB but -100{id} does, auto-correct it.
    This handles common user mistakes where they forget the -100 prefix for channels.
    """
    if not config.display_chat_ids or not db:
        return

    all_chats = await db.get_all_chats()
    existing_ids = {c["id"] for c in all_chats}

    normalized = set()
    # The specific ids here are the operator's own config, but this runs in the
    # long-lived viewer whose logs ship off-box, so it reports COUNTS rather than
    # the ids themselves (the chat-id logging rule). "Which id" is answerable from
    # the operator's own DISPLAY_CHAT_IDS setting; the warning only needs to say
    # that some entry did not resolve.
    auto_corrected = 0
    unresolved = 0
    for chat_id in config.display_chat_ids:
        if chat_id in existing_ids:
            # ID exists as-is
            normalized.add(chat_id)
        elif chat_id > 0:
            # Positive ID not found - try -100 prefix (channel/supergroup format)
            marked_id = -1000000000000 - chat_id
            if marked_id in existing_ids:
                auto_corrected += 1
                normalized.add(marked_id)
            else:
                unresolved += 1
                normalized.add(chat_id)  # Keep original, might be backed up later
        else:
            # Negative ID not found
            unresolved += 1
            normalized.add(chat_id)

    if auto_corrected:
        logger.warning(
            f"DISPLAY_CHAT_IDS: auto-corrected {auto_corrected} positive "
            f"entr{'y' if auto_corrected == 1 else 'ies'} to marked (channel/supergroup) format"
        )
    if unresolved:
        logger.warning(
            f"DISPLAY_CHAT_IDS: {unresolved} configured chat(s) not found in the database; "
            "verify the DISPLAY_CHAT_IDS setting"
        )

    config.display_chat_ids = normalized


# Background tasks
stats_task: asyncio.Task | None = None
_session_cleanup_task: asyncio.Task | None = None

# Real-time listener (PostgreSQL LISTEN/NOTIFY)
realtime_listener: RealtimeListener | None = None

# Push notification manager (Web Push API)
push_manager: PushNotificationManager | None = None


# The realtime/push side resolves a writer-side chat id to its row (ref, account,
# title) once per event; a short TTL keeps a busy chat from re-querying per event.
_broadcast_chat_cache: dict[tuple[int | None, int], tuple[float, dict | None]] = {}
_BROADCAST_CHAT_CACHE_TTL_SECONDS = 60


async def _broadcast_chat_row(chat_id: int, account_id: int | None = None) -> dict | None:
    """Chat row for a realtime event's chat id, or None when it cannot be addressed.

    The writer side (listener/backup) speaks chat ids; every outward frame and
    push payload speaks refs. Since 8.0 two accounts can share a chat id, so
    the payload's capturing account (#315) scopes the lookup to the row that
    was actually written. A legacy payload without account_id keeps the old
    guard: an id that resolves to no row — or ambiguously — drops the event
    rather than emit a frame that names a chat id.
    """
    if not db:
        return None
    cache_key = (account_id, chat_id)
    cached = _broadcast_chat_cache.get(cache_key)
    if cached is not None and time.monotonic() - cached[0] <= _BROADCAST_CHAT_CACHE_TTL_SECONDS:
        return cached[1]
    try:
        chat = await db.get_chat_by_id(chat_id, account_id=account_id)
    except Exception as e:
        logger.warning(f"Realtime chat resolution failed ({type(e).__name__}); dropping event")
        return None
    if chat is not None and not chat.get("ref"):
        chat = None
    _broadcast_chat_cache[cache_key] = (time.monotonic(), chat)
    return chat


async def _account_sender_name(sender_id: Any, account_id: int | None) -> str | None:
    """The sender's name from the private chat ``account_id`` holds with them, or None."""
    if not isinstance(sender_id, int) or isinstance(sender_id, bool) or sender_id <= 0 or account_id is None:
        return None
    row = await db.get_chat_by_id(sender_id, account_id=account_id)
    if not row:
        return None
    return resolve_sender_display_name(None, row.get("first_name"), row.get("last_name"), row.get("username"))


async def handle_realtime_notification(payload: dict):
    """Handle real-time notifications and broadcast to WebSocket clients + push notifications."""
    notification_type = payload.get("type")
    chat_id = payload.get("chat_id")
    # The capturing account (in the payload since #315). bool is an int
    # subclass, so exclude it explicitly; any non-int falls back to the
    # legacy unscoped lookup and its drop-on-ambiguity guard.
    account_id = payload.get("account_id")
    if not isinstance(account_id, int) or isinstance(account_id, bool):
        account_id = None
    data = payload.get("data", {})

    # Check if this chat is allowed (respects DISPLAY_CHAT_IDS restriction)
    if config.display_chat_ids and chat_id not in config.display_chat_ids:
        # This viewer is restricted to specific chats, ignore notifications for other chats
        return

    chat = await _broadcast_chat_row(chat_id, account_id)
    if chat is None:
        return
    chat_ref = chat["ref"]

    if notification_type == "new_message":
        message = data.get("message")
        if isinstance(message, dict) and "raw_data" in message:
            message = {**message, "raw_data": _with_string_document_ids(message["raw_data"])}
        frame = {"type": "new_message", "chat_ref": chat_ref, "message": message}
        no_download_frame = None
        if isinstance(message, dict):
            no_download_message = message
            if isinstance(message.get("media"), dict):
                media, no_download_media = _frame_media(message["media"], message.get("id"), chat_ref)
                frame["message"] = {**message, "media": media}
                no_download_message = {**message, "media": no_download_media}
            # A login whose downloads are off gets the frame the messages
            # route would give it: no media URL or path, and no vCard text.
            raw_data = message.get("raw_data")
            if _without_contact_vcard(raw_data) is not raw_data:
                no_download_message = {**no_download_message, "raw_data": _without_contact_vcard(raw_data)}
            if no_download_message is not message:
                no_download_frame = {**frame, "message": no_download_message}
        await ws_manager.broadcast_to_chat(chat, frame, no_download_message=no_download_frame)

        # Send Web Push notification for new messages
        if push_manager and push_manager.is_enabled:
            message = data.get("message", {})
            chat_title = chat.get("title") or "Telegram"

            # One precedence rule for "who sent this row" — the shared helper,
            # fed from the payload the listener already enriches with the API
            # row shape (first/last/username), so the common path costs no DB
            # query. The lookup below remains only for payloads that carry no
            # user fields at all.
            sender_name = resolve_sender_display_name(
                message.get("sender_name"),
                message.get("first_name"),
                message.get("last_name"),
                message.get("username"),
            )
            account_sender_name = sender_name
            if sender_name is None and message.get("sender_id") and db:
                sender = await db.get_user_by_id(message.get("sender_id"))
                if sender:
                    sender_name = resolve_sender_display_name(
                        None, sender.get("first_name"), sender.get("last_name"), sender.get("username")
                    )
                account_sender_name = await _account_sender_name(message.get("sender_id"), chat.get("account_id"))
            sender_name = sender_name or ""

            await push_manager.notify_new_message(
                chat_id=chat_id,
                chat_ref=chat_ref,
                chat_title=chat_title,
                sender_name=sender_name,
                message_text=message.get("text", "") or "[Media]",
                message_id=message.get("id", 0),
                account_id=chat.get("account_id"),
                account_sender_name=account_sender_name or "",
            )

    elif notification_type == "edit":
        frame = {
            "type": "edit",
            "chat_ref": chat_ref,
            "message_id": data.get("message_id"),
            "new_text": data.get("new_text"),
            "edit_date": data.get("edit_date"),
            "edit_hide": data.get("edit_hide"),
            **({"entities": _string_document_ids(data["entities"])} if "entities" in data else {}),
        }
        # The edit replaced the photo or file: its current media, shaped like
        # the messages API's. No key means the media did not change.
        no_download_frame = None
        if isinstance(data.get("media"), dict):
            media, no_download_media = _frame_media(data["media"], data.get("message_id"), chat_ref)
            frame["media"] = media
            no_download_frame = {**frame, "media": no_download_media}
        await ws_manager.broadcast_to_chat(chat, frame, no_download_message=no_download_frame)
    elif notification_type == "delete":
        await ws_manager.broadcast_to_chat(
            chat,
            {
                "type": "delete",
                "chat_ref": chat_ref,
                "message_id": data.get("message_id"),
                "deletion_mode": data.get("deletion_mode", "hard"),
                "deleted_at": data.get("deleted_at"),
            },
        )
    elif notification_type == "pin":
        await ws_manager.broadcast_to_chat(
            chat,
            {
                "type": "pin",
                "chat_ref": chat_ref,
                "message_ids": data.get("message_ids", []),
                "pinned": data.get("pinned", True),
            },
        )
    elif notification_type == "reaction":
        await ws_manager.broadcast_to_chat(
            chat,
            {
                "type": "reaction",
                "chat_ref": chat_ref,
                "message_id": data.get("message_id"),
                "reactions": data.get("reactions", []),
            },
        )
    elif notification_type == "transcript":
        # Ids and status only (docs/TRANSCRIPTION.md). The storage media id
        # stays out of the frame: it spells the chat id, which never reaches
        # the browser. The message id names the bubble inside the chat, and
        # the browser fetches the rows from the chat-scoped transcripts route.
        await ws_manager.broadcast_to_chat(
            chat,
            {
                "type": "transcript",
                "chat_ref": chat_ref,
                "message_id": data.get("message_id"),
                "transcript_id": data.get("transcript_id"),
                "status": data.get("status"),
            },
        )


async def session_cleanup_task():
    """Periodically evict expired sessions and stale rate limit entries."""
    while True:
        try:
            await asyncio.sleep(_SESSION_CLEANUP_INTERVAL)
            now = time.time()
            expired = [k for k, v in _sessions.items() if now - v.created_at > AUTH_SESSION_SECONDS]
            for k in expired:
                _sessions.pop(k, None)
            if expired:
                logger.info(f"Cleaned up {len(expired)} expired sessions from cache")
                # An expired session must lose its socket too, or the principal
                # keeps receiving frames from the grant it was admitted with.
                # Closing them HERE rather than re-checking the session on the
                # broadcast path is the choice that cannot regress delivery
                # latency: this runs once per sweep over a list the sweep has
                # already built, while a per-frame check would add a session
                # lookup to every message for every subscribed socket.
                await ws_manager.close_for(session_keys=expired)
            # Also clean DB
            if db:
                try:
                    db_cleaned = await db.cleanup_expired_sessions(AUTH_SESSION_SECONDS)
                    if db_cleaned:
                        logger.info(f"Cleaned up {db_cleaned} expired sessions from database")
                except Exception as e:
                    logger.warning(f"DB session cleanup failed: {e}")
            await _revalidate_all_cached_sessions()
            stale_ips = [ip for ip, ts in _login_attempts.items() if all(now - t > _LOGIN_RATE_WINDOW for t in ts)]
            for ip in stale_ips:
                _login_attempts.pop(ip, None)
            _sweep_transcript_asks(now)
        except asyncio.CancelledError:
            break
        except Exception as e:
            logger.error(f"Session cleanup error: {e}")


async def stats_calculation_scheduler():
    """Background task that runs stats calculation daily at configured hour."""
    while True:
        try:
            # Get current time in configured timezone
            tz = ZoneInfo(config.viewer_timezone)
            now = datetime.now(tz)

            # Calculate next run time (configured hour, e.g., 3am)
            target_hour = config.stats_calculation_hour
            next_run = now.replace(hour=target_hour, minute=0, second=0, microsecond=0)

            # If we've passed the target time today, schedule for tomorrow
            if now.hour >= target_hour:
                next_run = next_run + timedelta(days=1)

            # Wait until next run
            wait_seconds = (next_run - now).total_seconds()
            logger.info(
                f"Stats calculation scheduled for {next_run.strftime('%Y-%m-%d %H:%M')} ({wait_seconds / 3600:.1f}h from now)"
            )
            await asyncio.sleep(wait_seconds)

            # Run stats calculation
            logger.info("Running scheduled stats calculation...")
            await db.calculate_and_store_statistics(storage_path=config.backup_path)
            logger.info("Stats calculation completed")

        except asyncio.CancelledError:
            logger.info("Stats calculation scheduler cancelled")
            break
        except Exception as e:
            logger.error(f"Error in stats calculation scheduler: {describe_exception(e)}")
            # Wait an hour before retrying on error
            await asyncio.sleep(3600)


def _refuse_foreign_session_rows(rows: list[dict[str, Any]]) -> None:
    """Stop startup if viewer_sessions holds a row this viewer did not write.

    A direct downgrade from v10 leaves hashed session rows behind. This viewer
    compares the cookie with the stored token as is, so such a row would let
    anyone who read the stored value sign in with it. The message names no
    token and no user.
    """
    for row in rows:
        token = row.get("token")
        if not isinstance(token, str) or not _SESSION_TOKEN_RE.fullmatch(token):
            raise RuntimeError(
                "viewer_sessions holds rows that this viewer did not write, for example "
                "from a v10 viewer. Refusing to start so they cannot become logins. "
                "Stop the backup and viewer. From the restored 9.x Compose directory on the host, "
                "run sh /path/to/v10/scripts/rollback-viewer.sh --revoke-all using your v10 checkout. "
                "For native installations, follow the rollback instructions in the upgrade guide."
            )


@asynccontextmanager
async def lifespan(app: FastAPI) -> AsyncGenerator[None]:
    """Manage application lifecycle - initialize and cleanup database."""
    global db, stats_task, _session_cleanup_task
    logger.info("Initializing database connection...")
    db_manager = await init_database()
    db = DatabaseAdapter(db_manager)
    logger.info("Database connection established")

    # Before anything writes: a database a newer viewer used must not hand its
    # session rows to this one. Read errors stop startup too (fail closed).
    session_rows = await db.load_all_sessions()
    _refuse_foreign_session_rows(session_rows)

    # Normalize display chat IDs (auto-correct missing -100 prefix)
    await _normalize_display_chat_ids()

    # Check if stats have ever been calculated, if not, run initial calculation
    stats_calculated_at = await db.get_metadata("stats_calculated_at")
    if not stats_calculated_at:
        logger.info("No cached stats found, running initial calculation...")
        try:
            await db.calculate_and_store_statistics(storage_path=config.backup_path)
        except Exception as e:
            logger.warning(f"Initial stats calculation failed: {e}")

    # Restore persistent sessions from database
    if AUTH_ENABLED:
        try:
            rows = session_rows
            now = time.time()
            restored = 0
            for row in rows:
                if now - row["created_at"] > AUTH_SESSION_SECONDS:
                    continue  # skip expired, cleanup task will purge from DB
                # Grants come from the v8.0.0 columns only; an unreadable grant
                # restores as an EMPTY one (sees nothing) rather than being
                # dropped or widened. The legacy allowed_chat_ids is never read.
                allowed_accounts, allowed_chat_refs = _grants_from_row(row)
                _sessions[row["token"]] = SessionData(
                    username=row["username"],
                    role=row["role"],
                    allowed_accounts=allowed_accounts,
                    allowed_chat_refs=allowed_chat_refs,
                    no_download=bool(row.get("no_download", 0)),
                    source_token_id=row.get("source_token_id"),
                    created_at=row["created_at"],
                    last_accessed=row["last_accessed"],
                )
                restored += 1
            if restored:
                logger.info(f"Restored {restored} sessions from database")
        except Exception as e:
            logger.warning(f"Failed to restore sessions from database: {e}")

    # Start background tasks
    stats_task = asyncio.create_task(stats_calculation_scheduler())
    _session_cleanup_task = asyncio.create_task(session_cleanup_task())
    logger.info(
        f"Stats calculation scheduler started (runs daily at {config.stats_calculation_hour}:00 {config.viewer_timezone})"
    )

    # Start real-time listener (auto-detects PostgreSQL vs SQLite)
    global realtime_listener
    db_manager_instance = await get_db_manager()
    realtime_listener = RealtimeListener(db_manager_instance, callback=handle_realtime_notification)
    await realtime_listener.init()
    await realtime_listener.start()
    logger.info("Real-time listener started (auto-detected database type)")

    # Initialize Web Push notifications (if enabled)
    global push_manager
    if config.push_notifications == "full":
        from .push import PushNotificationManager

        push_manager = PushNotificationManager(db, config, configured_principals=_configured_principals())
        push_enabled = await push_manager.initialize()
        if push_enabled:
            logger.info("Web Push notifications enabled (PUSH_NOTIFICATIONS=full)")
        else:
            logger.warning("Web Push notifications failed to initialize")
    else:
        logger.info(f"Push notifications mode: {config.push_notifications}")

    yield

    # Cleanup
    if realtime_listener:
        await realtime_listener.stop()

    for task in [stats_task, _session_cleanup_task]:
        if task:
            task.cancel()
            try:
                await task
            except asyncio.CancelledError:
                pass

    logger.info("Closing database connection...")
    await close_database()
    logger.info("Database connection closed")


app = FastAPI(title="Archive-TG", lifespan=lifespan)

# Enable CORS
# CORS_ORIGINS env var: comma-separated list of allowed origins (default: "*")
# When using "*", credentials are disabled for security (browser requirement)
_cors_origins_raw = os.getenv("CORS_ORIGINS", "*").strip()
_cors_origins = [o.strip() for o in _cors_origins_raw.split(",") if o.strip()]
_cors_allow_credentials = _cors_origins != ["*"]

app.add_middleware(
    CORSMiddleware,
    allow_origins=_cors_origins,
    allow_credentials=_cors_allow_credentials,
    allow_methods=["GET", "POST", "PUT", "DELETE"],
    allow_headers=["*"],
)


@app.middleware("http")
async def add_security_headers(request: Request, call_next):
    """Add security headers to all responses."""
    response = await call_next(request)
    response.headers["X-Content-Type-Options"] = "nosniff"
    response.headers["X-Frame-Options"] = "SAMEORIGIN"
    response.headers["Referrer-Policy"] = "strict-origin-when-cross-origin"
    response.headers["Content-Security-Policy"] = (
        "default-src 'self'; "
        # Every third-party asset is vendored under /static/vendor, so no
        # remote host belongs in this policy: a compromised CDN can no longer
        # ship script into the archive session at all. 'unsafe-inline' and
        # 'unsafe-eval' remain for the inline SPA script and the Tailwind
        # play runtime.
        "script-src 'self' 'unsafe-inline' 'unsafe-eval'; "
        "style-src 'self' 'unsafe-inline'; "
        "img-src 'self' data: blob:; "
        "media-src 'self' blob:; "
        # 'self' also covers the same-origin /ws/updates socket: CSP3 matches
        # ws/wss upgrades of the page origin. Scheme-wide ws:/wss: would let
        # injected script exfiltrate to any WebSocket host.
        "connect-src 'self'; "
        "font-src 'self'"
    )
    return response


# ============================================================================
# Multi-User Authentication (v7.0.0)
# ============================================================================


def _sanitize_theme_slug(value: str) -> str:
    """A theme id is a strict slug or nothing.

    The value is baked into the served page inside a JS string (the pre-paint
    boot script), so anything that is not a plain slug is dropped rather than
    escaped. The client additionally checks it against its theme list.
    """
    value = value.strip().lower()
    return value if re.fullmatch(r"[a-z]{3,16}", value) else ""


def _sanitize_chat_background(value: str) -> str:
    """The chat wallpaper's file name under /static, or "" for none.

    A bare name: no separator can appear, so the value cannot address anything
    outside the static directory, and no quote, parenthesis, semicolon or angle
    bracket can appear, so it cannot break out of the CSS declaration it is
    baked into. Anything else is dropped rather than escaped, like the theme
    slug above. A name that matches but does not exist simply 404s and the pane
    keeps its plain background.
    """
    value = value.strip()
    return value if re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{0,127}", value) else ""


def _chat_background_css(name: str) -> str:
    """The declarations that turn the wallpaper on, or "" when there is none.

    Injected into its own rule after every palette block, so it overrides the
    shared defaults and each palette's own wallpaper. The operator's picture
    replaces the palette's line pattern and gradient. The tint is the palette's
    neutral canvas (--tg-n950: near white on the light palettes, near black on
    the dark ones), so one image sits correctly under a light and a dark palette
    instead of only one of them. The pills over the pane (dates, the floating
    date, service messages, notes) turn into the panel colour with the panel's
    text, because a translucent pill over a photo is not readable.
    """
    if not name:
        return ""
    return (
        f"--viewer-chat-background: url('/static/{name}');"
        " --viewer-chat-tint: linear-gradient(rgb(var(--tg-n950) / 0.55), rgb(var(--tg-n950) / 0.55));"
        " --tg-wall-pattern: none; --tg-wall-gradient: none;"
        " --tg-service-bg: rgb(var(--tg-sidebar)); --tg-service-fg: rgb(var(--tg-text));"
        " --tg-float-pill-bg: rgb(var(--tg-sidebar));"
    )


def _media_open_capabilities() -> dict:
    """Which of the info panel's Open buttons the operator configured a command for."""
    return {"file": bool(config.media_open_cmd), "path": bool(config.media_open_path_cmd)}


# Default palette for browsers with no saved choice. A user's picker choice
# (localStorage) always wins over this.
VIEWER_DEFAULT_THEME = _sanitize_theme_slug(os.getenv("VIEWER_DEFAULT_THEME", ""))
VIEWER_CHAT_BACKGROUND = _sanitize_chat_background(os.getenv("VIEWER_CHAT_BACKGROUND", ""))
_configured_chat_background = os.getenv("VIEWER_CHAT_BACKGROUND", "").strip()
if _configured_chat_background and not VIEWER_CHAT_BACKGROUND:
    # A name that cannot be a name: say so, or the pane is just silently plain.
    logger.warning("VIEWER_CHAT_BACKGROUND is not a plain file name and was ignored")
elif VIEWER_CHAT_BACKGROUND and not (Path(__file__).parent / "static" / VIEWER_CHAT_BACKGROUND).is_file():
    logger.warning(
        "VIEWER_CHAT_BACKGROUND names a file the viewer cannot see; mount it into the "
        "container's static directory (see docker-compose.yml)"
    )

VIEWER_USERNAME = os.getenv("VIEWER_USERNAME", "").strip()
VIEWER_PASSWORD = os.getenv("VIEWER_PASSWORD", "").strip()
AUTH_ENABLED = bool(VIEWER_USERNAME and VIEWER_PASSWORD)
ALLOW_ANONYMOUS_VIEWER = os.getenv("ALLOW_ANONYMOUS_VIEWER", "false").lower() == "true"
TRUST_PROXY_HEADERS = os.getenv("TRUST_PROXY_HEADERS", "false").lower() == "true"
AUTH_COOKIE_NAME = "viewer_auth"

# Trusted Proxy Authentication (v7.9.0)
AUTH_PROXY_HEADER = os.getenv("AUTH_PROXY_HEADER", "").strip()
AUTH_PROXY_ADMIN_USERS = {u.strip() for u in os.getenv("AUTH_PROXY_ADMIN_USERS", "").split(",") if u.strip()}
AUTH_PROXY_DEFAULT_ACCESS = os.getenv("AUTH_PROXY_DEFAULT_ACCESS", "none").strip().lower()
_PROXY_AUTH_ENABLED = bool(AUTH_PROXY_HEADER)

# OpenID Connect single sign-on. Signs the user in by minting the same session
# cookie a password login does, so it needs VIEWER_USERNAME/VIEWER_PASSWORD set.
OIDC_CONFIG = oidc.OIDCConfig.from_env()

AUTH_SESSION_DAYS = int(os.getenv("AUTH_SESSION_DAYS", "30"))
AUTH_SESSION_SECONDS = AUTH_SESSION_DAYS * 24 * 60 * 60
_MAX_SESSIONS_PER_USER = 10
# Every viewer_sessions token a 9.x viewer writes is secrets.token_urlsafe(32):
# 43 characters of the URL-safe alphabet, unchanged since sessions moved to the
# database in 7.1.0. A row of any other shape was written by something else,
# for example a v10 viewer that stores SHA-256 of the cookie. Restoring such a
# row would turn a stored digest into a working cookie.
_SESSION_TOKEN_RE = re.compile(r"[A-Za-z0-9_-]{43}")
_SESSION_CLEANUP_INTERVAL = 900  # 15 minutes
# A cached session is checked against viewer_sessions again once this old, so a
# session ended by another viewer process stops working here too.
_SESSION_REVALIDATE_SECONDS = 60
# After a failed re-check the next one waits this long, so a database outage
# costs one read and one warning per session every few seconds, not per request.
_SESSION_REVALIDATE_RETRY_SECONDS = 10
_LOGIN_RATE_LIMIT = 15  # max attempts
_LOGIN_RATE_WINDOW = 300  # per 5 minutes

if AUTH_ENABLED:
    logger.info(f"Viewer authentication is ENABLED (Master: {VIEWER_USERNAME}, Session: {AUTH_SESSION_DAYS} days)")
elif _PROXY_AUTH_ENABLED:
    logger.info(f"Trusted proxy authentication is ENABLED (Header: {AUTH_PROXY_HEADER})")
elif ALLOW_ANONYMOUS_VIEWER:
    logger.warning("Viewer authentication is DISABLED by explicit ALLOW_ANONYMOUS_VIEWER=true")
else:
    logger.error(
        "Viewer authentication is not configured. Set VIEWER_USERNAME/VIEWER_PASSWORD or ALLOW_ANONYMOUS_VIEWER=true"
    )

_OIDC_REQUIRED_VARS = ("OIDC_ISSUER", "OIDC_CLIENT_ID", "OIDC_CLIENT_SECRET", "OIDC_REDIRECT_URI")
if OIDC_CONFIG and AUTH_ENABLED:
    logger.info(f"OpenID Connect single sign-on is ENABLED (Issuer: {OIDC_CONFIG.issuer})")
elif OIDC_CONFIG:
    logger.warning("OIDC_* is set but single sign-on is OFF: it needs VIEWER_USERNAME and VIEWER_PASSWORD")
elif any(k.startswith("OIDC_") and v.strip() for k, v in os.environ.items()):
    _missing = [k for k in _OIDC_REQUIRED_VARS if not os.getenv(k, "").strip()]
    logger.warning(f"OIDC_* is set but incomplete, single sign-on is OFF; missing: {', '.join(_missing)}")


@dataclass
class UserContext:
    """The authenticated principal and its v8.0.0 entitlement.

    ``allowed_accounts``/``allowed_chat_refs``: None = unrestricted; a set is
    the grant, and the EMPTY set (what an unparseable stored grant parses to)
    denies everything. The legacy allowed_chat_ids column no longer reaches
    this context — 8.0 code never reads it.
    """

    username: str
    role: str  # "master", "viewer", or "token"
    allowed_accounts: set[int] | None = None  # None = all accounts
    allowed_chat_refs: set[str] | None = None  # None = all chats
    no_download: bool = False  # v7.2.0: restrict file downloads


@dataclass
class SessionData:
    username: str
    role: str
    allowed_accounts: set[int] | None = None
    allowed_chat_refs: set[str] | None = None
    no_download: bool = False
    source_token_id: int | None = None  # v7.2.0: tracks originating share token for revocation
    created_at: float = field(default_factory=time.time)
    last_accessed: float = field(default_factory=time.time)
    validated_at: float = field(default_factory=time.time)  # last time its database row was seen


_sessions: dict[str, SessionData] = {}
_login_attempts: dict[str, list[float]] = {}  # ip -> list of timestamps
# Transcript button presses: client key -> timestamps inside the window.
# TRANSCRIPTION_ASK_RATE_LIMIT is presses per client per this many seconds.
_transcript_asks: dict[str, list[float]] = {}
_TRANSCRIPT_ASK_WINDOW = 600
# What a press refused for TRANSCRIPTION_ASK_MAX_OPEN says to wait. The
# waiting rows leave the count only when a drain of the backup picks them up,
# every TRANSCRIPTION_DRAIN_INTERVAL_MINUTES under `schedule`. The viewer does
# not read the backup's settings, so this is a polling hint: the default
# interval, 15 minutes.
_TRANSCRIPT_ASK_FULL_RETRY_SECONDS = 900
# An ask older than this stops counting toward TRANSCRIPTION_ASK_MAX_OPEN, so
# asks no backup run picks up cannot hold the cap full for good.
_TRANSCRIPT_ASK_WAIT_WINDOW = timedelta(hours=24)
# Holds the count and the insert of a capped press together, so presses
# arriving at once cannot all pass the same count.
_transcript_ask_lock = asyncio.Lock()


def _grants_from_row(row: dict) -> tuple[set[int] | None, set[str] | None]:
    """(allowed_accounts, allowed_chat_refs) of a viewer/session/token row, fail-closed.

    The grant lives ONLY in the v8.0.0 columns migration 022 populated. Each
    parses independently — NULL means unrestricted, anything unreadable becomes
    the empty set, which denies. The legacy allowed_chat_ids is never a grant
    source; its one permitted use is the deny-only guard below: a row carrying
    a legacy grant while BOTH new columns are NULL is an unconverted 7.x
    restriction (022 converts every such row, so a live one means the migration
    was bypassed), and reading it as unrestricted would be exactly the fail-open
    this design exists to prevent. Such a row gets the empty grant.
    """
    accounts = parse_entitlement_column(row.get("allowed_accounts"), int)
    refs = parse_entitlement_column(row.get("allowed_chat_refs"), str)
    if accounts is None and refs is None and row.get("allowed_chat_ids") is not None:
        logger.warning("Viewer identity carries an unconverted legacy grant; denying all chats")
        return set(), set()
    return accounts, refs


@dataclass(frozen=True)
class ChatContext:
    """One resolved, entitlement-checked chat: what a ref-addressed route works with."""

    account_id: int
    chat_id: int
    ref: str
    type: str | None = None


def _chat_scope(user: UserContext) -> ChatScope:
    """The three visibility rules for ``user``, as one object Python and SQL share.

    This is where the operator's config and the session's grant are combined,
    and the ONLY place that combination is written down. Two different
    meanings of "empty" meet here, so both are spelled out:

    * ``config.display_chat_ids`` is operator config — unset (empty/None) means
      the operator asked for no filter, so it becomes ``ids=None``.
    * ``allowed_accounts`` / ``allowed_chat_refs`` are entitlements — ``None``
      means unrestricted, and the EMPTY set means entitled to nothing and is
      passed through as an empty set so it denies every chat.

    ChatScope.allows() then decides per row (websocket delivery, ref resolver)
    and ChatScope.sql_predicates() decides in the WHERE clause (the chat list),
    from these same three fields.
    """
    return ChatScope.build(
        ids=config.display_chat_ids or None,
        accounts=user.allowed_accounts,
        refs=user.allowed_chat_refs,
    )


def _chat_visible(user: UserContext, chat: dict) -> bool:
    """Whether ``user`` may see ``chat`` (a row dict carrying id, account_id, ref).

    One rule for every surface — HTTP routes, websocket broadcast, and the
    resolver below all decide through here, and the chat list decides through
    the SQL twin of the very same ChatScope. The operator's DISPLAY_CHAT_IDS
    filter binds every role (as get_user_chat_ids did); entitlements bind
    sessions whose grant is a set (masters carry None).
    """
    return _chat_scope(user).allows(chat)


async def _sender_source(user: UserContext) -> SenderSource:
    """Where ``user`` reads sender details from, decided from the grant alone (``sender_source_for``)."""
    return await sender_source_for(db, user.allowed_accounts, user.allowed_chat_refs)


def _user_is_restricted(user: UserContext) -> bool:
    """True when the visible-chat set is narrower than "everything"."""
    return not _chat_scope(user).unrestricted


_VISIBLE_BYTES_TTL_SECONDS = 300
_visible_bytes_cache: dict[frozenset[tuple[int, int]], tuple[float, int]] = {}


async def _visible_media_bytes(pairs: set[tuple[int, int]]) -> int:
    """``db.get_visible_media_bytes`` behind a short cache: it scans the viewer's media rows."""
    key = frozenset(pairs)
    now = time.monotonic()
    hit = _visible_bytes_cache.get(key)
    if hit is not None and now - hit[0] < _VISIBLE_BYTES_TTL_SECONDS:
        return hit[1]
    value = await db.get_visible_media_bytes(pairs)
    if len(_visible_bytes_cache) > 256:
        _visible_bytes_cache.clear()
    _visible_bytes_cache[key] = (now, value)
    return value


async def _visible_chat_pair_set(user: UserContext) -> set[tuple[int, int]] | None:
    """``(account_id, chat_id)`` pairs the user may see, or None when unrestricted.

    The bridge that lets key-addressed internals (folder counts, cached stats)
    keep working: entitlements are ref-based, so the keys come from the chat
    rows the grant selects — selected BY the grant in SQL, so a viewer entitled
    to one chat reads one key and no message dates.

    The account is half the key. A bare chat id stopped naming a chat in 8.0,
    when the primary key became ``(account_id, id)``: two accounts' copies of a
    channel share an id, and two accounts' conversations with the same person
    share one while holding entirely different messages. Filtering by id alone
    credited a restricted principal with the other account's rows.
    """
    scope = _chat_scope(user)
    if scope.unrestricted:
        return None
    return await db.get_visible_chat_pairs(scope)


def _scoped_chat_counts(raw: Any, visible: set[tuple[int, int]]) -> dict[tuple[int, int], int]:
    """Entitled ``(account, chat) -> count``, read out of one of the cached blob's per-chat maps.

    Used for message counts and for downloaded media counts and bytes.

    Fail closed, and for two reasons rather than one. The original: an absent
    or empty map (a failed startup calculation) must scope a restricted viewer
    to zeros, never to the archive-wide numbers this scoping exists to hide.
    The new one: a blob written before 8.12.2 is keyed by bare chat id, which
    cannot say which account a count belongs to, so every key of it fails to
    parse and the viewer reads zeros until the next calculation. The daily job
    refreshes it, and ``POST /api/stats/refresh`` does it on demand.
    """
    if not isinstance(raw, dict):
        return {}
    counts: dict[tuple[int, int], int] = {}
    for key, value in raw.items():
        pair = parse_account_chat_stats_key(key)
        # bool is an int subclass, and a JSON `true` is not a count.
        if pair is None or pair not in visible or not isinstance(value, int) or isinstance(value, bool):
            continue
        counts[pair] = value
    return counts


async def _resolve_chat_ref(chat_ref: str, user: UserContext) -> ChatContext:
    """The ONE resolver: opaque ref -> entitled ChatContext, or 404.

    Unknown, malformed, and forbidden refs are indistinguishable — same status,
    same body, and the same single indexed SELECT for every candidate string,
    so neither the response nor its latency says whether a chat exists. A 503
    (database down) is the only other outcome; it carries no per-chat signal.
    """
    if not db:
        raise HTTPException(status_code=503, detail="Database not available")
    try:
        chat = await db.get_chat_by_ref(chat_ref)
    except Exception as e:
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise
    if not chat or not _chat_visible(user, chat):
        raise HTTPException(status_code=404, detail="Chat not found")
    return ChatContext(account_id=chat["account_id"], chat_id=chat["id"], ref=chat["ref"], type=chat.get("type"))


def _hash_password(password: str, salt: str) -> str:
    return hashlib.pbkdf2_hmac("sha256", password.encode(), salt.encode(), 600_000).hex()


def _verify_password(password: str, salt: str, password_hash: str) -> bool:
    return secrets.compare_digest(_hash_password(password, salt), password_hash)


def _hash_token(plaintext_token: str, salt: str) -> str:
    """Share-token twin of _hash_password: token salts are hex, password salts are raw.

    600k rounds take ~50ms, so every caller must run this via asyncio.to_thread —
    inline it would stall the event loop for the duration (matches the login/
    create-viewer/update-viewer hashing sites).
    """
    return hashlib.pbkdf2_hmac("sha256", plaintext_token.encode(), bytes.fromhex(salt), 600_000).hex()


def _check_rate_limit(ip: str) -> bool:
    """Returns True if the request is within rate limits."""
    now = time.time()
    attempts = _login_attempts.get(ip, [])
    attempts = [t for t in attempts if now - t < _LOGIN_RATE_WINDOW]
    _login_attempts[ip] = attempts
    return len(attempts) < _LOGIN_RATE_LIMIT


def _record_login_attempt(ip: str) -> None:
    _login_attempts.setdefault(ip, []).append(time.time())


def _get_client_ip(request: Request) -> str:
    """Return the rate-limit/audit IP, only trusting proxy headers when explicitly enabled."""
    direct_ip = request.client.host if request.client else "unknown"
    if not TRUST_PROXY_HEADERS:
        return direct_ip

    forwarded = request.headers.get("x-forwarded-for", "").split(",")[0].strip()
    return forwarded or request.headers.get("x-real-ip", "") or direct_ip


def _websocket_origin_allowed(websocket: WebSocket) -> bool:
    """Allow same-origin WebSockets and explicitly configured CORS origins."""
    origin = websocket.headers.get("origin")
    if not origin:
        return True

    parsed = urlparse(origin)
    origin_host = parsed.netloc
    host = websocket.headers.get("host", "")
    if origin_host and origin_host == host:
        return True

    allowed_origins = [o.strip() for o in os.getenv("CORS_ORIGINS", "*").split(",") if o.strip()]
    return origin in allowed_origins


try:
    from asyncpg import CannotConnectNowError, PostgresConnectionError, TooManyConnectionsError

    _ASYNCPG_CONNECTION_ERRORS: tuple[type[Exception], ...] = (
        PostgresConnectionError,
        TooManyConnectionsError,
        CannotConnectNowError,
    )
except ImportError:  # asyncpg may be absent when running SQLite-only installs
    _ASYNCPG_CONNECTION_ERRORS = ()


def _is_db_connection_error(exc: Exception) -> bool:
    """Check if an exception indicates the database is unreachable (vs. e.g. a constraint violation)."""
    current: BaseException | None = exc
    for _ in range(10):
        if current is None:
            break
        # Only connection-shaped OS errors count. Bare OSError is the base of
        # every filesystem fault (NotADirectoryError, PermissionError, ENOSPC),
        # and matching it here sent operators to debug the database while the
        # media volume or thumbnail cache was the broken part. DB connect and
        # DNS failures on database paths arrive wrapped in OperationalError,
        # which the next branch already catches.
        if isinstance(current, ConnectionError | TimeoutError):
            return True
        if isinstance(current, OperationalError):
            return True
        if isinstance(current, DBAPIError) and current.connection_invalidated:
            return True
        if _ASYNCPG_CONNECTION_ERRORS and isinstance(current, _ASYNCPG_CONNECTION_ERRORS):
            return True
        current = getattr(current, "__cause__", None) or getattr(current, "__context__", None)
    return False


async def _create_session(
    username: str,
    role: str,
    allowed_accounts: set[int] | None = None,
    allowed_chat_refs: set[str] | None = None,
    no_download: bool = False,
    source_token_id: int | None = None,
) -> str:
    """Create a new session, evicting oldest if user exceeds max sessions."""
    user_sessions = [(k, v) for k, v in _sessions.items() if v.username == username]
    if len(user_sessions) >= _MAX_SESSIONS_PER_USER:
        user_sessions.sort(key=lambda x: x[1].created_at)
        evicted = [token for token, _ in user_sessions[: len(user_sessions) - _MAX_SESSIONS_PER_USER + 1]]
        for token in evicted:
            _sessions.pop(token, None)
            if db:
                try:
                    await db.delete_session(token)
                except Exception:
                    pass
        # Eviction deletes a session like any other revocation, so it closes
        # that session's sockets too.
        await ws_manager.close_for(session_keys=evicted)

    now = time.time()
    token = secrets.token_urlsafe(32)
    _sessions[token] = SessionData(
        username=username,
        role=role,
        allowed_accounts=allowed_accounts,
        allowed_chat_refs=allowed_chat_refs,
        no_download=no_download,
        source_token_id=source_token_id,
        created_at=now,
        last_accessed=now,
    )

    # Persist to database. A failed write keeps the login, but only until the
    # first re-check that can read the table: a session without a row counts
    # as ended there, see _revalidate_cached_session.
    if db:
        try:
            accounts_json = json.dumps(sorted(allowed_accounts)) if allowed_accounts is not None else None
            refs_json = json.dumps(sorted(allowed_chat_refs)) if allowed_chat_refs is not None else None
            restricted = accounts_json is not None or refs_json is not None
            await db.save_session(
                token=token,
                username=username,
                role=role,
                # Rollback tombstone: a 7.x binary reads allowed_chat_ids, and
                # NULL there means "everything" — so a restricted 8.0 session
                # writes the empty grant, which denies under rollback too.
                allowed_chat_ids="[]" if restricted else None,
                allowed_accounts=accounts_json,
                allowed_chat_refs=refs_json,
                created_at=now,
                last_accessed=now,
                no_download=1 if no_download else 0,
                source_token_id=source_token_id,
            )
        except Exception as e:
            logger.warning(f"Failed to persist session to database: {e}")

    return token


async def _purge_push_subscriptions(username: str) -> None:
    """Delete every stored push channel owned by ``username``.

    A push subscription outlives every session: the push service delivers to
    the browser with no cookie and no socket involved, so revoking sessions
    alone leaves a revoked principal still being notified. Best-effort by
    design — a failure here must not abort the rest of a revocation, and
    PushNotificationManager.get_subscriptions re-checks owner liveness at send
    time as the backstop for exactly that case.

    Deletion is per USERNAME, not per browser: the server cannot tell which
    endpoint belongs to which session, so logging out of one browser drops the
    user's other browsers' subscriptions too. They re-subscribe on their next
    load; the reverse (leaving a revoked channel armed) is the unsafe half.
    """
    if not db:
        return
    try:
        deleted = await db.delete_push_subscriptions_for_username(username=username)
    except Exception as e:
        logger.warning(f"Failed to delete push subscriptions ({type(e).__name__})")
        return
    if deleted:
        logger.info(f"Deleted {deleted} push subscription(s) for a revoked principal")


async def _invalidate_user_sessions(username: str) -> None:
    """Revoke everything a username holds: sessions, open sockets, push channels.

    The single choke point for viewer update/disable/delete. Sessions are only
    the credential; the socket and the push subscription are live delivery
    channels that keep working after the session row is gone, so all three end
    here.
    """
    to_remove = [k for k, v in _sessions.items() if v.username == username]
    for k in to_remove:
        _sessions.pop(k, None)
    if db:
        try:
            await db.delete_user_sessions(username)
        except Exception as e:
            logger.warning(f"Failed to delete DB sessions for {username}: {e}")
    await ws_manager.close_for(username=username)
    await _purge_push_subscriptions(username)


async def _invalidate_token_sessions(token_id: int) -> None:
    """Revoke everything a share token holds (on revoke/delete/update).

    The token's push channels are stored under the session username the token
    minted, so they are purged for each username the revoked sessions carried.
    A token whose sessions are all already gone leaves no username to purge
    here — get_subscriptions' owner-liveness check is what silences that row.
    """
    to_remove = [(k, v.username) for k, v in _sessions.items() if v.source_token_id == token_id]
    for k, _ in to_remove:
        _sessions.pop(k, None)
    if db:
        try:
            await db.delete_sessions_by_source_token_id(token_id)
        except Exception as e:
            logger.warning(f"Failed to delete token sessions for token_id={token_id}: {e}")
    await ws_manager.close_for(source_token_id=token_id)
    for username in {username for _, username in to_remove}:
        await _purge_push_subscriptions(username)


def _configured_principals() -> set[str]:
    """Usernames that exist by CONFIGURATION rather than by a viewer_accounts row.

    The env master, the trusted-proxy admins and the anonymous viewer never
    have an account row, so a liveness check against viewer_accounts would read
    them as deleted and silence their push notifications. The database cannot
    prove a configured principal dead; only the operator's config can.
    """
    names = {VIEWER_USERNAME, *AUTH_PROXY_ADMIN_USERS}
    if ALLOW_ANONYMOUS_VIEWER:
        names.add("anonymous")
    if OIDC_CONFIG:
        names.update(OIDC_CONFIG.admin_users)
    return {name for name in names if name}


def _get_secure_cookies(request: Request) -> bool:
    secure_env = os.getenv("SECURE_COOKIES", "").strip().lower()
    if secure_env == "true":
        return True
    if secure_env == "false":
        return False
    forwarded_proto = request.headers.get("x-forwarded-proto", "")
    return forwarded_proto == "https" or str(request.url.scheme) == "https"


async def _drop_cached_sessions(tokens: Iterable[str]) -> None:
    """Forget cached sessions whose database rows are gone, and close their sockets."""
    tokens = list(tokens)
    for token in tokens:
        _sessions.pop(token, None)
    if tokens:
        await ws_manager.close_for(session_keys=tokens)


async def _revalidate_cached_session(auth_cookie: str, session: SessionData) -> SessionData | None:
    """Return the cached session, or None once its database row is gone.

    The cache is per process. Another viewer on the same database, or the
    end-all admin action, deletes rows this process still holds in memory, so
    a cached entry is re-read from viewer_sessions once it is older than
    _SESSION_REVALIDATE_SECONDS. A missing row always means ended, also for a
    login whose write failed: writing that row back later would bring back a
    session an end-all on another viewer already ended. A database error keeps
    the session and tries again _SESSION_REVALIDATE_RETRY_SECONDS later.
    """
    now = time.time()
    if not db or now - session.validated_at < _SESSION_REVALIDATE_SECONDS:
        return session
    try:
        row = await db.get_session(auth_cookie)
    except Exception as e:
        logger.warning(f"Session revalidation failed ({type(e).__name__}); keeping the cached session")
        session.validated_at = _revalidate_retry_at(now)
        return session
    if row is None:
        await _drop_cached_sessions((auth_cookie,))
        return None
    session.validated_at = now
    return session


def _revalidate_retry_at(now: float) -> float:
    """The validated_at that makes the next re-check due _SESSION_REVALIDATE_RETRY_SECONDS from now."""
    return now - _SESSION_REVALIDATE_SECONDS + _SESSION_REVALIDATE_RETRY_SECONDS


async def _revalidate_all_cached_sessions() -> None:
    """Sweep twin of _revalidate_cached_session for sessions that make no requests.

    A browser that only holds a socket never passes through _resolve_session,
    so the sweep checks every stale cache entry against one read of the table
    and closes the sockets of the ones whose rows are gone.
    """
    if not db:
        return
    cutoff = time.time() - _SESSION_REVALIDATE_SECONDS
    stale = {token: session for token, session in _sessions.items() if session.validated_at < cutoff}
    if not stale:
        return
    try:
        live = {row["token"] for row in await db.load_all_sessions()}
    except Exception as e:
        logger.warning(f"Session revalidation sweep failed ({type(e).__name__})")
        return
    now = time.time()
    gone = []
    for token, session in stale.items():
        if _sessions.get(token) is not session:
            continue  # replaced or removed while the table was read
        if token in live:
            session.validated_at = now
        else:
            gone.append(token)
    await _drop_cached_sessions(gone)
    if gone:
        logger.info(f"Dropped {len(gone)} cached sessions whose database rows are gone")


def _is_configured_master(username: str) -> bool:
    """Whether the current config still makes ``username`` a master: the env master or an OIDC admin."""
    if username == VIEWER_USERNAME:
        return True
    return OIDC_CONFIG is not None and username in OIDC_CONFIG.admin_users


async def _end_unconfigured_master(auth_cookie: str, session: SessionData | None) -> SessionData | None:
    """The session, or None after ending it when it is a master session the config no longer backs.

    A master session is stored with its role, so taking an identity out of
    OIDC_ADMIN_USERS (or renaming VIEWER_USERNAME) would otherwise leave its
    browsers master until the session expires. Proxy admins need no such
    check: their header is resolved again on every request.
    """
    if session is None or session.role != "master" or _is_configured_master(session.username):
        return session
    _sessions.pop(auth_cookie, None)
    if db:
        try:
            await db.delete_session(auth_cookie)
        except Exception:
            pass
    await ws_manager.close_for(session_keys=(auth_cookie,))
    logger.info("Ended a master session whose identity is no longer configured as an admin")
    return None


async def _resolve_session(auth_cookie: str) -> SessionData | None:
    """Look up session from in-memory cache, falling back to DB if needed."""
    session = _sessions.get(auth_cookie)
    if session:
        return await _end_unconfigured_master(auth_cookie, await _revalidate_cached_session(auth_cookie, session))

    if not db:
        return None

    try:
        row = await db.get_session(auth_cookie)
    except Exception:
        return None

    if not row or time.time() - row["created_at"] > AUTH_SESSION_SECONDS:
        return None

    # v8.0.0 grant columns only; unreadable parses to the empty grant (denies).
    allowed_accounts, allowed_chat_refs = _grants_from_row(row)

    session = SessionData(
        username=row["username"],
        role=row["role"],
        allowed_accounts=allowed_accounts,
        allowed_chat_refs=allowed_chat_refs,
        no_download=bool(row.get("no_download", 0)),
        source_token_id=row.get("source_token_id"),
        created_at=row["created_at"],
        last_accessed=row["last_accessed"],
    )
    _sessions[auth_cookie] = session
    return await _end_unconfigured_master(auth_cookie, session)


async def _resolve_proxy_user(
    proxy_username: str,
    admin_users: Iterable[str] | None = None,
    default_access: str | None = None,
    created_by: str = "proxy-auth",
) -> UserContext:
    """Resolve a trusted proxy-authenticated user to a UserContext.

    Admin users (in AUTH_PROXY_ADMIN_USERS) get master role with full access.
    Other users are auto-created as viewer accounts with access determined by
    AUTH_PROXY_DEFAULT_ACCESS (none = no chats until admin grants, all = full access).
    OIDC logins pass their own admin list, default access and created_by.
    """
    if admin_users is None:
        admin_users = AUTH_PROXY_ADMIN_USERS
    if default_access is None:
        default_access = AUTH_PROXY_DEFAULT_ACCESS
    if proxy_username in admin_users:
        return UserContext(username=proxy_username, role="master")

    # Look up or auto-create viewer account
    if db:
        viewer = await db.get_viewer_by_username(proxy_username)
        if viewer:
            if not viewer["is_active"]:
                raise HTTPException(status_code=403, detail="Account disabled")
            allowed_accounts, allowed_chat_refs = _grants_from_row(viewer)
            return UserContext(
                username=proxy_username,
                role="viewer",
                allowed_accounts=allowed_accounts,
                allowed_chat_refs=allowed_chat_refs,
                no_download=bool(viewer.get("no_download", 0)),
            )

        # Auto-create with configured default access. The grant lives in
        # allowed_chat_refs; allowed_chat_ids carries the matching rollback
        # tombstone ("[]" = nothing under 7.x too, never fail-open NULL).
        refs_json = None  # None = all chats
        if default_access != "all":
            refs_json = "[]"  # Empty = no chats until admin grants access
        await db.create_viewer_account(
            username=proxy_username,
            password_hash="",
            salt="proxy-auth",
            allowed_chat_ids=refs_json,
            allowed_chat_refs=refs_json,
            created_by=created_by,
            is_active=1,
        )
        logger.info(f"Auto-created {created_by} viewer account")

        refs_set: set[str] | None = None if default_access == "all" else set()
        return UserContext(username=proxy_username, role="viewer", allowed_chat_refs=refs_set)

    # No DB — proxy admin users are the only ones that work without DB
    raise HTTPException(status_code=503, detail="Database required for proxy authentication")


async def _resolve_user_context(proxy_header_value: str | None, auth_cookie: str | None) -> UserContext:
    """Resolve the authenticated principal from a proxy header value and a session cookie.

    One resolver for every transport. The proxy header is tried first and, when
    it is absent, resolution FALLS THROUGH to the session cookie — enabling
    AUTH_PROXY_HEADER never turns the cookie check off. The WebSocket upgrade
    used to make that decision on its own and skipped the cookie branch whenever
    proxy auth was configured, which admitted credential-less sockets and gave
    authenticated viewers a socket with no chat ACL.

    Raises HTTPException when the caller cannot be tied to a principal.
    """
    if not AUTH_ENABLED and not _PROXY_AUTH_ENABLED:
        if ALLOW_ANONYMOUS_VIEWER:
            # Read-only viewer, not master: anonymous internet users must never get
            # admin capabilities (create viewers, mint tokens, read audit log, settings).
            return UserContext(username="anonymous", role="viewer", no_download=False)
        raise HTTPException(status_code=503, detail="Viewer authentication is not configured")

    # Trusted proxy header authentication (v7.9.0)
    if _PROXY_AUTH_ENABLED:
        proxy_user = (proxy_header_value or "").strip()
        if proxy_user:
            return await _resolve_proxy_user(proxy_user)

    if not AUTH_ENABLED:
        raise HTTPException(status_code=401, detail="Unauthorized")

    if not auth_cookie:
        raise HTTPException(status_code=401, detail="Unauthorized")

    session = await _resolve_session(auth_cookie)
    if not session:
        raise HTTPException(status_code=401, detail="Unauthorized")

    if time.time() - session.created_at > AUTH_SESSION_SECONDS:
        # This request expires the session ahead of the sweep, which then never
        # sees it — so the socket it admitted has to be closed from here, or it
        # outlives every path that could have closed it.
        _sessions.pop(auth_cookie, None)
        await ws_manager.close_for(session_keys=(auth_cookie,))
        raise HTTPException(status_code=401, detail="Session expired")

    session.last_accessed = time.time()
    return UserContext(
        username=session.username,
        role=session.role,
        allowed_accounts=session.allowed_accounts,
        allowed_chat_refs=session.allowed_chat_refs,
        no_download=session.no_download,
    )


def _socket_identity(user: UserContext, auth_cookie: str | None) -> ConnectionIdentity:
    """The revocation coordinates to file a new socket under.

    Cookie-authenticated sockets are filed under their session key and, for a
    share-token session, the token that minted it — the two coordinates the
    revoking paths know. Proxy-header and anonymous sockets have no session, so
    the username is all there is; revoking such a principal is a viewer
    disable/delete, which matches on the username anyway. A cookie that
    resolved to a DIFFERENT principal than the one admitted (proxy auth won,
    with a stale cookie still attached) is not this socket's key and is
    ignored.
    """
    session = _sessions.get(auth_cookie) if auth_cookie else None
    if session is None or session.username != user.username:
        return ConnectionIdentity(username=user.username)
    return ConnectionIdentity(username=user.username, session_key=auth_cookie, source_token_id=session.source_token_id)


async def require_auth(
    request: Request, auth_cookie: str | None = Cookie(default=None, alias=AUTH_COOKIE_NAME)
) -> UserContext:
    """Dependency that enforces session-based auth. Returns UserContext."""
    proxy_header_value = request.headers.get(AUTH_PROXY_HEADER) if _PROXY_AUTH_ENABLED else None
    return await _resolve_user_context(proxy_header_value, auth_cookie)


def require_master(request: Request, user: UserContext = Depends(require_auth)) -> UserContext:
    """Dependency that requires master role. Blocked when X-Viewer-Only header is set."""
    if user.role != "master":
        raise HTTPException(status_code=403, detail="Admin access required")
    if request.headers.get("x-viewer-only", "").lower() == "true":
        raise HTTPException(status_code=403, detail="Admin access required")
    return user


async def require_chat(chat_ref: str, user: UserContext = Depends(require_auth)) -> ChatContext:
    """Dependency behind every {chat_ref} route: resolve + entitle, or a uniform 404.

    This single dependency replaces the per-route ACL preambles: by the time a
    handler body runs, the chat exists AND the caller may see it. FastAPI's
    per-request dependency cache shares the require_auth resolution with the
    handler's own ``user`` parameter.
    """
    return await _resolve_chat_ref(chat_ref, user)


def _without_contact_vcard(raw_data: object) -> object:
    """``raw_data`` without a shared contact's vCard text, for a no-download login.

    Releases before 9.0 kept a contact's vCard as a file such a login could not
    download; it is now read into ``raw_data.contact.vcard``. The viewer shows
    the name and the phone only, so the vCard text stays with the file rule.
    Returns a copy when it removes something, and ``raw_data`` itself otherwise.
    """
    if not isinstance(raw_data, dict):
        return raw_data
    contact = raw_data.get("contact")
    if not isinstance(contact, dict) or "vcard" not in contact:
        return raw_data
    return {**raw_data, "contact": {key: value for key, value in contact.items() if key != "vcard"}}


def _string_document_ids(entities: object) -> object:
    """Entities with each ``document_id`` (a custom emoji's) as a decimal string.

    A document id is above 2**53, so a JSON number loses its last digits in a
    browser's JSON.parse and in any JavaScript client. Returns a copy when it
    changes something, and ``entities`` itself otherwise. The exports keep the
    integers.
    """
    if not isinstance(entities, list):
        return entities

    def numeric(entity: object) -> bool:
        if not isinstance(entity, dict):
            return False
        value = entity.get("document_id")
        return isinstance(value, int) and not isinstance(value, bool)

    if not any(numeric(entity) for entity in entities):
        return entities
    return [{**entity, "document_id": str(entity["document_id"])} if numeric(entity) else entity for entity in entities]


def _with_string_document_ids(raw_data: object) -> object:
    """``raw_data`` whose entities carry string document ids (``_string_document_ids``)."""
    if not isinstance(raw_data, dict):
        return raw_data
    entities = _string_document_ids(raw_data.get("entities"))
    return raw_data if entities is raw_data.get("entities") else {**raw_data, "entities": entities}


def _strip_original_media_paths(messages: list[dict]) -> None:
    """Remove original media file paths, URLs and transcripts from API responses for no-download sessions.

    A transcript is the content of the audio in text form, so a login that
    may not hear the audio does not read it either (docs/TRANSCRIPTION.md).
    A shared contact's vCard text goes too (``_without_contact_vcard``).
    """
    for message in messages:
        if isinstance(message, dict) and "raw_data" in message:
            message["raw_data"] = _without_contact_vcard(message["raw_data"])
        media = message.get("media")
        if isinstance(media, dict):
            media["file_path"] = None
            media["url"] = None
            media["downloaded"] = False
            media["no_download"] = True
            media.pop("transcript", None)
            media.pop("transcripts", None)
        media_items = message.get("media_items")
        if isinstance(media_items, list):
            for item in media_items:
                if isinstance(item, dict):
                    item["file_path"] = None
                    item["url"] = None
                    item["downloaded"] = False
                    item["no_download"] = True
                    item.pop("transcript", None)
                    item.pop("transcripts", None)


# Setup paths
templates_dir = Path(__file__).parent / "templates"
static_dir = Path(__file__).parent / "static"


@app.get("/sw.js")
async def serve_service_worker():
    """
    Serve the service worker from root path with proper headers.

    The Service-Worker-Allowed header allows the SW to have scope '/'
    even though the file is served from /static/sw.js.
    """
    sw_path = static_dir / "sw.js"
    if not sw_path.exists():
        raise HTTPException(status_code=404, detail="Service worker not found")

    return FileResponse(sw_path, media_type="application/javascript", headers={"Service-Worker-Allowed": "/"})


# Mount static directory (no auth needed for CSS/JS/icons). On Windows,
# git can write the link to web/static as a text file, which cannot be mounted.
if static_dir.is_dir():
    app.mount("/static", StaticFiles(directory=static_dir), name="static")

# Media is served via authenticated endpoint below (not StaticFiles)
_media_root = Path(config.media_path).resolve() if os.path.exists(config.media_path) else None

# Thumbnail cache lives outside media root so it works with read-only media volumes
_thumb_cache_dir: Path | None = None


def _checked_media_path(path: str) -> str:
    """The traversal predicate every media-file path must pass before a read.

    Historically the folder segment WAS the authorization key (the pre-8.0
    path ACL read parts[0] as the chat id), and a traversal segment let the
    ACL read one folder while the filesystem read another: the ASGI server
    percent-decodes before routing, so ``%2e%2e`` reaches a route as a real
    ``..``. Authorization is row-mediated now, but the predicate still bounds
    every path that reaches the disk — avatar files funnel through here, and
    _media_relative_path applies the same rule to media rows' file_path.
    """
    if path.startswith("/") or ".." in path.split("/"):
        raise HTTPException(status_code=403, detail="Access denied")
    return path


# Types the viewer renders inline. Anything else is served as a download, so an
# archived file can never become an active document on the viewer's own origin.
_INLINE_MEDIA_FAMILIES = frozenset({"image", "video", "audio"})
# A .tgs sticker is read by the viewer's own fetch() and drawn on a canvas. A
# browser that navigates to one has no renderer for the type and downloads it.
_INLINE_MEDIA_EXTRA = frozenset({"application/pdf", "application/x-tgsticker"})
_INLINE_MEDIA_BLOCKED = frozenset({"image/svg+xml"})
# Served inline for the viewer's own player, but never handed to the operator's
# "Open" command: a .tgs is a gzip archive a desktop opener would unpack.
_NOT_OPENABLE_MEDIA = frozenset({"application/x-tgsticker"})


def _inline_media_type(filename: str) -> str | None:
    """Content type to serve a media file with inline, or None when it must download.

    The stored name is chosen by whoever sent the file: sanitize_media_filename
    strips separators but keeps the extension verbatim, so a contact can archive
    ``report.html``. Serving that with its guessed type makes it a same-origin
    document holding the viewer's session — stored XSS with a plain attachment.
    Only the families the viewer actually renders inline (<img>, <video>,
    <audio>, plus PDF and the .tgs sticker the viewer draws) get a real type;
    everything else, including SVG (an SVG navigated to directly executes its
    script), becomes an octet-stream attachment.
    """
    guessed, _ = mimetypes.guess_type(filename)
    if not guessed or guessed in _INLINE_MEDIA_BLOCKED:
        return None
    if guessed in _INLINE_MEDIA_EXTRA or guessed.split("/", 1)[0] in _INLINE_MEDIA_FAMILIES:
        return guessed
    return None


def _parse_media_key(media_key: str) -> tuple[int, str] | None:
    """Split the URL's ``{message_id}_{type}`` media key, or None when malformed.

    The type may itself contain underscores (``video_note``), so the split is
    on the FIRST separator only — mirroring how the storage key
    ``{chat_id}_{message_id}_{type}`` is built by the writers.
    """
    message_part, _, type_part = media_key.partition("_")
    if not type_part:
        return None
    try:
        message_id = int(message_part)
    except ValueError:
        return None
    return message_id, type_part


# The URL key's second part for an earlier media: ``v`` and its number among
# the message's earlier media (1 for the first kept). No media type is spelled
# that way, and a number too long for the key answers the uniform 404.
_MEDIA_VERSION_KEY_RE = re.compile(r"^v([1-9][0-9]{0,8})$")


def _media_version_number(type_part: str) -> int | None:
    """The earlier-media number a URL key's second part names, or None for a media type."""
    match = _MEDIA_VERSION_KEY_RE.match(type_part)
    return int(match.group(1)) if match else None


def _media_version_key(message_id: object, number: object) -> str | None:
    """The chat-free URL key ``{message_id}_v{number}`` of an earlier media, or None."""
    if message_id is None or number is None:
        return None
    return f"{message_id}_v{number}"


# A media row an edit gave new media is re-keyed ``…_v{n}``
# (``reconcile_media_row``), while its URL key stays ``{message_id}_{type}``.
_REKEYED_MEDIA_ID_RE = re.compile(r"_v([0-9]+)$")


def _current_media_url(chat_ref: str, media_key: str, storage_id: object, prefix: str = "/media/") -> str:
    """The URL of a message's current media, which changes when an edit replaces it.

    The URL key names the message and the type, so a photo replaced by
    another photo keeps it, and a browser that cached the old bytes (the
    thumbnail for a day) would keep showing them. The re-keyed row's number
    rides along as ``?v=``, which the server ignores.
    """
    url = f"{prefix}{chat_ref}/{_encode_media_key(media_key)}"
    match = _REKEYED_MEDIA_ID_RE.search(storage_id) if isinstance(storage_id, str) else None
    return f"{url}?v={match.group(1)}" if match else url


def _url_media_key(message_id: object, media_type: object) -> str | None:
    """The chat-free URL key ``{message_id}_{type}`` for a media row, or None.

    Built from the two values the key actually names, never by slicing the
    storage id. The sweep spells that id ``{chat}_{msg}_{type}`` so slicing
    happened to work; the Telegram Desktop importer spells it
    ``import_{chat}_{msg}``, so slicing produced no key at all and the media
    silently lost its URL (#423). The row carries ``message_id`` and ``type``
    whatever it is filed under, so this is correct for every ingest path —
    including any future one.
    """
    if message_id is None or not media_type or not isinstance(media_type, str):
        return None
    return f"{message_id}_{media_type}"


def _media_relative_path(file_path: str | None) -> str | None:
    """``media_utils.media_relative_path`` against this viewer's media root."""
    return media_relative_path(file_path, _media_root)


def _resolve_media_file(relative_path: str):
    """``media_utils.resolve_media_file`` against this viewer's media root."""
    return resolve_media_file(relative_path, _media_root)


async def _entitled_media_row(chat: ChatContext, media_key: str, *, earlier_media: bool = True) -> dict:
    """Media row for an already-entitled chat + URL key, or the uniform 404.

    The row lookup IS the authorization for the bytes: the chat id comes from
    the resolved chat and rides into SQL as a predicate, so a key can only ever
    select media belonging to the chat the ref named. A malformed key and a
    missing row answer identically.

    This used to REBUILD the storage id (``{chat_id}_{message_id}_{type}``) and
    query by it, which made the chat bound a property of one f-string. It also
    found nothing for a Telegram Desktop import, whose rows are filed under
    ``import_{chat}_{msg}`` — the file was on disk and the viewer said "Media
    not found" (#423). Asking by column fixes both: the bound is explicit, and
    the row is found whatever its id spells.

    An earlier media an edit replaced is addressed as ``{message_id}_v{n}``
    (``_media_version_key``) and found the same way, bound to the same chat.
    ``earlier_media=False`` refuses such a key, for routes that write.
    """
    parsed = _parse_media_key(media_key)
    row = None
    if parsed is not None:
        message_id, media_type = parsed
        number = _media_version_number(media_type)
        if number is not None:
            if earlier_media:
                row = await db.get_media_version(chat.chat_id, message_id, number, account_id=chat.account_id)
        else:
            row = await db.get_media_for_message(chat.chat_id, message_id, media_type, account_id=chat.account_id)
    if row is None:
        raise HTTPException(status_code=404, detail="File not found")
    return row


# Every archive file the viewer serves (originals, thumbnails, avatars) sits
# behind a permission check, but its URL names the chat and the media, not the
# session. A browser allowed to reuse its copy for a while could show it again
# after a logout, or after the viewer lost access to the chat, without asking.
# "no-cache" lets the browser keep the copy but makes it ask the server before
# every reuse. That conditional request runs the same checks as the first one:
# a live, entitled session gets a 304 and shows its copy, anyone else gets the
# 401, 403 or 404 the route answers. "private" keeps shared caches out.
GATED_MEDIA_CACHE_CONTROL = "private, no-cache"


def _is_not_modified(request_headers: Headers, response_headers: Headers) -> bool:
    """Whether the request's validators still match the file (RFC 9110, 13.2.2).

    If-None-Match wins when present (weak comparison, ``*`` matches any file);
    If-Modified-Since is read only without it. An unparseable date is "modified".
    """
    if_none_match = request_headers.get("if-none-match")
    if if_none_match is not None:
        tags = {tag.strip().removeprefix("W/") for tag in if_none_match.split(",")}
        return "*" in tags or response_headers["etag"] in tags
    if_modified_since = request_headers.get("if-modified-since")
    if if_modified_since is None:
        return False
    try:
        since = parsedate_to_datetime(if_modified_since)
    except TypeError, ValueError:
        return False
    if since.tzinfo is None:
        since = since.replace(tzinfo=UTC)
    return parsedate_to_datetime(response_headers["last-modified"]) <= since


class _NotModified(Exception):
    """Raised inside the send wrapper once the 304 is out, so the file is never read."""


class GatedFileResponse(FileResponse):
    """A FileResponse for access-controlled archive files that answers 304.

    Starlette's FileResponse sends ETag and Last-Modified but always answers
    200 with the whole file; only StaticFiles evaluates the conditional
    headers. With ``no-cache`` every reuse is a conditional request, so without
    a 304 each one would move the whole file again. The routes build this
    response only after their permission checks passed, so a 304 is only ever
    sent to a request that passed them.

    The file is stat'ed and read by Starlette alone: this class only watches
    the response start it sends. When the request's validators still match the
    ETag and Last-Modified in that start, a 304 goes out in its place and the
    file read is cut short. Touching the path here would put a second
    filesystem call on a value the routes derive from the request, which the
    containment checks in the routes already bound.

    An ``etag`` from the caller names the file where one URL can answer with
    different files. It is then the only validator: a date says nothing about
    which file a kept copy is, so none is sent and none is accepted, neither
    for a 304 nor to complete a partial copy (``If-Range``).
    """

    def __init__(
        self,
        path: str | os.PathLike[str],
        media_type: str | None = None,
        cache_control: str = GATED_MEDIA_CACHE_CONTROL,
        etag: str | None = None,
    ) -> None:
        headers = {"Cache-Control": cache_control}
        if etag is not None:
            headers["ETag"] = etag
        super().__init__(path, media_type=media_type, headers=headers)
        self._only_etag = etag

    def _without_date_validators(self, scope: Scope) -> Scope:
        """``scope`` without a condition that a date, or another file's ETag, could satisfy."""
        dropped = {b"if-modified-since"}
        if Headers(scope=scope).get("if-range", self._only_etag) != self._only_etag:
            dropped |= {b"if-range", b"range"}
        return {**scope, "headers": [(name, value) for name, value in scope["headers"] if name.lower() not in dropped]}

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        conditional = scope.get("method", "") in ("GET", "HEAD")
        if self._only_etag is not None:
            scope = self._without_date_validators(scope)
        request_headers = Headers(scope=scope)

        async def gate(message: Message) -> None:
            if self._only_etag is not None and message["type"] == "http.response.start":
                kept = [(name, value) for name, value in message["headers"] if name.lower() != b"last-modified"]
                message = {**message, "headers": kept}
            if conditional and message["type"] == "http.response.start" and message["status"] == 200:
                response_headers = Headers(raw=message["headers"])
                if _is_not_modified(request_headers, response_headers):
                    not_modified = Response(
                        status_code=304,
                        headers={"Cache-Control": response_headers["cache-control"], "ETag": response_headers["etag"]},
                    )
                    await not_modified(scope, receive, send)
                    raise _NotModified
            await send(message)

        try:
            await super().__call__(scope, receive, gate)
        except _NotModified:
            return


def _avatar_file_response(avatar_path: str, *, senders: SenderSource):
    """Serve an avatars/ file with the containment avatars always had.

    The default validator is built from the file's time and size. With
    ``SenderSource.ACCOUNT`` it names the photo itself and is the only one,
    because one URL can then mean another photo than the copy a browser
    already holds.
    """
    checked = _checked_media_path(avatar_path)
    # Containment twice over: the lexical check first (normpath + prefix, the
    # form static analysis reads as a path sanitizer), then the resolved one
    # that also bounds a symlink.
    root = str(_media_root)
    normalized = os.path.normpath(os.path.join(root, checked))
    if not normalized.startswith(root + os.sep):
        raise HTTPException(status_code=404, detail="File not found")
    try:
        resolved = Path(normalized).resolve(strict=True)
    except OSError, ValueError:
        raise HTTPException(status_code=404, detail="File not found")
    if not resolved.is_relative_to(_media_root) or not resolved.is_file():
        raise HTTPException(status_code=404, detail="File not found")
    if senders is SenderSource.ARCHIVE:
        return GatedFileResponse(resolved)
    photo = hashlib.sha256(resolved.name.encode()).hexdigest()[:32]
    return GatedFileResponse(resolved, etag=f'"photo-{photo}"')


# Sender resolution for /media/avatar/{chat_ref}/{message_id}: one indexed
# message lookup per (chat, message), cached briefly so a page of avatars does
# not re-query per request.
_sender_lookup_cache: dict[tuple[int, int, int], tuple[float, int | None]] = {}
_SENDER_LOOKUP_CACHE_TTL_SECONDS = 300


async def _message_sender_id(chat: ChatContext, message_id: int) -> int | None:
    key = (chat.account_id, chat.chat_id, message_id)
    cached = _sender_lookup_cache.get(key)
    if cached is not None and time.monotonic() - cached[0] <= _SENDER_LOOKUP_CACHE_TTL_SECONDS:
        return cached[1]
    sender_id = await db.get_message_sender_id(chat.chat_id, message_id, account_id=chat.account_id)
    _sender_lookup_cache[key] = (time.monotonic(), sender_id)
    return sender_id


# Route order matters only for /media/avatar/{chat_ref}: it shares the
# two-segment shape with /media/{chat_ref}/{media_key}, and registration order
# is what makes the literal win. A real ref can never collide with the literal
# — token_urlsafe(16) is always 22 characters.
@app.get("/media/thumb/{size}/{chat_ref}/{media_key}")
async def serve_thumbnail(
    size: int,
    media_key: str,
    chat: ChatContext = Depends(require_chat),
    user: UserContext = Depends(require_auth),
):
    """Serve on-demand generated thumbnails, addressed by chat ref + media key."""
    if not _media_root:
        raise HTTPException(status_code=404, detail="Media directory not configured")

    if user.no_download:
        raise HTTPException(status_code=403, detail="Downloads disabled for this account")

    row = await _entitled_media_row(chat, media_key)
    relative = _media_relative_path(row.get("file_path"))
    if relative is None:
        raise HTTPException(status_code=404, detail="Thumbnail not available")
    folder, _, filename = relative.rpartition("/")
    if not folder:
        raise HTTPException(status_code=404, detail="Thumbnail not available")

    from .thumbnails import ensure_thumbnail, resolve_cache_dir

    global _thumb_cache_dir
    if _thumb_cache_dir is None:
        _thumb_cache_dir = resolve_cache_dir(_media_root)

    # ensure_thumbnail resolves the path and bounds it at the media root, so a
    # symlink cannot take the read outside it; authorization is the media row.
    result = await ensure_thumbnail(_media_root, size, folder, filename, cache_dir=_thumb_cache_dir)
    if not result:
        raise HTTPException(status_code=404, detail="Thumbnail not available")

    thumb_path, _resolved_folder = result
    return GatedFileResponse(thumb_path, media_type="image/webp")


def _sender_avatar_kind(sender_id: int | None, chat: ChatContext) -> str | None:
    """The avatar folder kind for a message sender, or None for no avatar.

    A user's avatar comes from the users folder. A negative id is a group or a
    channel. Only the open chat itself gets its avatar as a sender: an
    anonymous group admin posts as the group (#862), and the reader is
    entitled to that chat. Another channel a member posts as stays without
    one, because the reader may have no access to it.
    """
    if not sender_id:
        return None
    if sender_id > 0:
        return "private"
    if sender_id == chat.chat_id:
        return "chat"
    return None


@app.get("/media/avatar/{chat_ref}/{message_id}")
async def serve_sender_avatar(
    message_id: int, chat: ChatContext = Depends(require_chat), user: UserContext = Depends(require_auth)
):
    """Serve the avatar of the sender of one message in an entitled chat.

    Addressed by (chat ref, message id) so no user id appears in the URL — for
    a private chat the peer's user id IS the chat id. Being entitled to the
    chat is the membership proof: the sender is resolved from the message row,
    which replaces the old visible-membership probe. Available for no-download
    accounts like every avatar (UI chrome, not archive content).
    """
    if not _media_root:
        raise HTTPException(status_code=404, detail="Media directory not configured")

    sender_id = await _message_sender_id(chat, message_id)
    kind = _sender_avatar_kind(sender_id, chat)
    if kind is None:
        raise HTTPException(status_code=404, detail="File not found")
    senders = await _sender_source(user)
    if senders is not SenderSource.ARCHIVE:
        return await _recorded_avatar_response(chat.account_id, sender_id, kind)
    # The photo this chat's account sees for the sender, when it holds a DM
    # with them (or for the chat itself, when the group is the sender); any
    # other sender keeps the newest-file fallback.
    photo_id = await db.get_avatar_photo_id(sender_id, account_id=chat.account_id)
    if photo_id is None and await _avatar_seen_removed(sender_id, chat.account_id):
        raise HTTPException(status_code=404, detail="File not found")
    avatar_path = _get_cached_avatar_path(sender_id, kind, photo_id)
    if not avatar_path:
        raise HTTPException(status_code=404, detail="File not found")
    return _avatar_file_response(avatar_path, senders=senders)


async def _recorded_avatar_paths(wanted: Iterable[tuple[int, int, str]]) -> dict[tuple[int, int], str]:
    """The photo file each account recorded for an id, keyed by ``(account_id, id)``.

    ``wanted`` yields ``(account_id, id, kind)``. The avatar folder holds the
    photos of every account and a file name does not say whose it is, so only
    the ids the account itself recorded are looked up. The bytes routes and the
    links in the lists all answer from here with ``SenderSource.ACCOUNT``.
    """
    kinds = {(account_id, chat_id): kind for account_id, chat_id, kind in wanted}
    recorded = await db.get_recorded_avatar_photos(kinds)
    paths: dict[tuple[int, int], str] = {}
    for key, photo_ids in recorded.items():
        path = next(filter(None, (_exact_avatar_path(key[1], kinds[key], photo_id) for photo_id in photo_ids)), None)
        if path:
            paths[key] = path
    return paths


async def _recorded_avatar_response(account_id: int, chat_id: int, kind: str):
    """Serve the photo ``account_id`` recorded for ``chat_id``, or 404."""
    avatar_path = (await _recorded_avatar_paths([(account_id, chat_id, kind)])).get((account_id, chat_id))
    if not avatar_path:
        raise HTTPException(status_code=404, detail="File not found")
    return _avatar_file_response(avatar_path, senders=SenderSource.ACCOUNT)


async def _avatar_removals_for(rows) -> set[tuple[int, int]]:
    """Which ``(account_id, chat_id)`` of the given rows saw their photo removed.

    ``rows`` yields ``(account_id, chat_id, recorded_photo_id)``; only rows
    whose recorded id is None can be removals, so only those are asked, in
    one query. A lookup failure reads as "no removal seen", the pre-history
    answer, so a list never fails because of its decorations.
    """
    pairs = [(account_id, chat_id) for account_id, chat_id, photo_id in rows if photo_id is None]
    pairs = [(a, c) for a, c in pairs if isinstance(a, int) and isinstance(c, int)]
    if not pairs:
        return set()
    try:
        removed = await db.get_avatar_removals(pairs)
    except Exception as e:
        logger.error(f"Error reading avatar removals: {type(e).__name__}")
        return set()
    return removed if isinstance(removed, set) else set()


async def _chat_avatar_urls(rows: list[tuple], senders: SenderSource) -> list[str | None]:
    """The avatar URL of each ``(account_id, chat_id, type, ref, recorded_photo_id)`` row, or None.

    The bytes route re-resolves at serve time by the same rule; this only
    decides whether the viewer renders an <img> at all.
    """
    if senders is SenderSource.ARCHIVE:
        removed = await _avatar_removals_for((account_id, chat_id, photo) for account_id, chat_id, _, _, photo in rows)
        return [
            _chat_avatar_url(chat_id, chat_type, ref, photo, seen_removed=(account_id, chat_id) in removed)
            for account_id, chat_id, chat_type, ref, photo in rows
        ]
    try:
        paths = await _recorded_avatar_paths(
            (account_id, chat_id, chat_type or "private")
            for account_id, chat_id, chat_type, _, _ in rows
            if isinstance(account_id, int) and isinstance(chat_id, int)
        )
    except Exception as e:
        logger.error(f"Error reading recorded avatars: {type(e).__name__}")
        return [None] * len(rows)
    return [
        f"/media/avatar/{ref}" if ref and (account_id, chat_id) in paths else None
        for account_id, chat_id, _, ref, _ in rows
    ]


async def _avatar_seen_removed(chat_id: int, account_id: int) -> bool:
    """Whether ``account_id``'s latest avatar sighting for ``chat_id`` is a removal.

    Asked only when the recorded photo id is None: a removal the account saw
    must not be answered with another account's newest file, while a chat with
    no history at all (never recorded) keeps the newest-file answer.
    """
    history = await db.get_avatar_history(chat_id, account_id=account_id)
    return bool(history) and history[0]["photo_id"] is None


@app.get("/media/avatar/{chat_ref}")
async def serve_chat_avatar(
    chat: ChatContext = Depends(require_chat),
    photo_id: int | None = Query(None),
    user: UserContext = Depends(require_auth),
):
    """Serve a chat's avatar, addressed by its ref alone.

    ``photo_id`` asks for one earlier photo. It is served only when this
    account recorded it for this chat (the current id or a row in
    avatar_history), and only that exact file.
    """
    if not _media_root:
        raise HTTPException(status_code=404, detail="Media directory not configured")

    senders = await _sender_source(user)
    recorded = await db.get_avatar_photo_id(chat.chat_id, account_id=chat.account_id)
    if photo_id is not None:
        if photo_id != recorded:
            history = await db.get_avatar_history(chat.chat_id, account_id=chat.account_id)
            if photo_id not in {row["photo_id"] for row in history}:
                raise HTTPException(status_code=404, detail="File not found")
        avatar_path = _exact_avatar_path(chat.chat_id, chat.type or "private", photo_id)
        if not avatar_path:
            raise HTTPException(status_code=404, detail="File not found")
        return _avatar_file_response(avatar_path, senders=senders)

    if senders is not SenderSource.ARCHIVE:
        return await _recorded_avatar_response(chat.account_id, chat.chat_id, chat.type or "private")
    if recorded is None and await _avatar_seen_removed(chat.chat_id, chat.account_id):
        raise HTTPException(status_code=404, detail="File not found")
    avatar_path = _get_cached_avatar_path(chat.chat_id, chat.type or "private", recorded)
    if not avatar_path:
        raise HTTPException(status_code=404, detail="File not found")
    return _avatar_file_response(avatar_path, senders=senders)


# Custom (premium) emoji. A file is named after its document id and never
# rewritten (custom_emoji.py), so a browser may keep it for a year.
CUSTOM_EMOJI_CACHE_CONTROL = "private, max-age=31536000, immutable"
CUSTOM_EMOJI_MAX_IDS = 100
_CUSTOM_EMOJI_ID = re.compile(r"^\d{1,19}$")
_MAX_DOCUMENT_ID = 2**63 - 1
_CUSTOM_EMOJI_KINDS = {"webp": "image", "webm": "webm", "tgs": "tgs"}


def _require_some_chat(user: UserContext) -> None:
    """403 unless the login may read at least one chat.

    A custom emoji is the same public sticker-set file for every chat and
    account, so it is not tied to one chat: any grant that reads a chat may
    see it. No-download logins pass, as for profile photos (UI chrome, not a
    file someone sent).
    """
    if user.allowed_chat_refs == set() or user.allowed_accounts == set():
        raise HTTPException(status_code=403, detail="No chat granted")


def _custom_emoji_id(value: str) -> int | None:
    if not _CUSTOM_EMOJI_ID.match(value):
        return None
    number = int(value)
    return number if 0 < number <= _MAX_DOCUMENT_ID else None


def _custom_emoji_file(row: dict | None, document_id: int) -> str | None:
    """The stored file name of a downloaded row, when it is ``<this id>.<webp|tgs|webm>``."""
    if not row or not row.get("downloaded"):
        return None
    name = row.get("file_name")
    if not isinstance(name, str) or CUSTOM_EMOJI_FILE_RE.match(name) is None:
        return None
    return name if name.split(".", 1)[0] == str(document_id) else None


@app.get("/api/custom-emoji")
async def get_custom_emoji_info(ids: str = Query(...), user: UserContext = Depends(require_auth)):
    """What the viewer needs to draw custom emoji: ``{"<id>": {kind, alt, text_color, ready}}``.

    ``ids`` is 1 to 100 decimal document ids, comma separated. Keys are strings:
    a document id is above 2**53, where a JSON number loses digits in a
    browser. An id the archive does not know is left out. ``kind`` is
    "image", "webm" or "tgs" for a file the viewer can fetch, else null.
    """
    _require_some_chat(user)
    parts = ids.split(",")
    numbers = [_custom_emoji_id(part) for part in parts]
    if not 1 <= len(parts) <= CUSTOM_EMOJI_MAX_IDS or any(number is None for number in numbers):
        raise HTTPException(status_code=400, detail="ids must be 1 to 100 document ids")
    rows = await db.get_custom_emoji(numbers)
    answer: dict[str, dict] = {}
    for document_id, row in rows.items():
        name = _custom_emoji_file(row, document_id)
        kind = _CUSTOM_EMOJI_KINDS[name.rsplit(".", 1)[1]] if name else None
        answer[str(document_id)] = {
            "kind": kind,
            "alt": row.get("alt"),
            "text_color": bool(row.get("text_color")),
            "ready": kind is not None,
        }
    return answer


@app.get("/media/emoji/{document_id}")
async def serve_custom_emoji(document_id: str, user: UserContext = Depends(require_auth)):
    """Serve the file of one downloaded custom emoji from ``media/_emoji``."""
    if not _media_root:
        raise HTTPException(status_code=404, detail="Media directory not configured")
    _require_some_chat(user)
    number = _custom_emoji_id(document_id)
    if number is None:
        raise HTTPException(status_code=404, detail="File not found")
    name = _custom_emoji_file((await db.get_custom_emoji([number])).get(number), number)
    if name is None:
        raise HTTPException(status_code=404, detail="File not found")
    # The avatar containment: the lexical check, then the resolved one that
    # also bounds a symlink.
    root = str(_media_root)
    normalized = os.path.normpath(os.path.join(root, CUSTOM_EMOJI_DIR, name))
    if not normalized.startswith(os.path.join(root, CUSTOM_EMOJI_DIR) + os.sep):
        raise HTTPException(status_code=404, detail="File not found")
    try:
        resolved = Path(normalized).resolve(strict=True)
    except OSError, ValueError:
        raise HTTPException(status_code=404, detail="File not found")
    if not resolved.is_relative_to(_media_root) or not resolved.is_file():
        raise HTTPException(status_code=404, detail="File not found")
    media_type = _inline_media_type(resolved.name)
    if media_type is None:
        raise HTTPException(status_code=404, detail="File not found")
    return GatedFileResponse(resolved, media_type=media_type, cache_control=CUSTOM_EMOJI_CACHE_CONTROL)


@app.get("/media/{chat_ref}/{media_key}")
async def serve_media(
    media_key: str,
    download: int = Query(0),
    chat: ChatContext = Depends(require_chat),
    user: UserContext = Depends(require_auth),
):
    """Serve original media bytes, addressed by chat ref + ``{message_id}_{type}`` key.

    The bytes are selected THROUGH the media row (its file_path is the storage
    location; nothing moved on disk), and the resolved path still passes the
    same traversal/symlink containment the path-addressed route enforced.
    """
    if not _media_root:
        raise HTTPException(status_code=404, detail="Media directory not configured")

    # Server-side download restriction. Original media bytes are not served to
    # no-download users because a direct GET is indistinguishable from browser
    # inline rendering once the URL is known. Avatars have their own routes.
    if user.no_download:
        raise HTTPException(status_code=403, detail="Downloads disabled for this account")

    row = await _entitled_media_row(chat, media_key)
    relative = _media_relative_path(row.get("file_path"))
    if relative is None:
        raise HTTPException(status_code=404, detail="File not found")
    resolved = _resolve_media_file(relative)
    if resolved is None:
        raise HTTPException(status_code=404, detail="File not found")

    # ?download=1 forces a save instead of inline rendering. The saved name is the
    # DISPLAY name, not the storage name: on disk every file carries a uniqueness
    # prefix (``<file_id>_holiday.jpg``), and Media.file_name holds that same
    # prefixed basename, so a download otherwise landed as ``12345678_holiday.jpg``
    # while the gallery labelled it ``holiday.jpg``. media_display_filename is the
    # server-side twin of the viewer's getMediaDisplayName, so the saved name and
    # the gallery label agree. The viewer's download anchor also carries a
    # ``download="<display name>"`` attribute, but per the HTML download algorithm a
    # Content-Disposition: attachment filename takes precedence over it, so THIS
    # name is the one the browser writes.
    # The filename is attacker-influenced (it is the Telegram document name), so it
    # is percent-quoted and falls back to RFC 5987 whenever quoting changes the
    # string — every header-dangerous byte (CR, LF, ", ;, space) is escaped by that
    # quote(), so only unreserved characters survive verbatim. This mirrors
    # Starlette's own FileResponse header construction; it is written out here
    # rather than passed as filename= so the response call keeps the plain
    # GatedFileResponse(resolved) shape. Passing a user-derived filename= makes CodeQL
    # model the call as a filesystem sink and raise py/path-injection on
    # `resolved`, which is a false positive: containment is already enforced above
    # (reject ../absolute, resolve(strict=True), is_relative_to(_media_root)).
    # Default (no download param) stays inline for the types the viewer renders
    # inline; everything else is handed over as a download (see _inline_media_type).
    inline_type = _inline_media_type(resolved.name)
    response = GatedFileResponse(resolved, media_type=inline_type or "application/octet-stream")
    if download or inline_type is None:
        download_name = media_display_filename(row.get("file_name") or resolved.name)
        quoted = quote(download_name)
        response.headers["Content-Disposition"] = (
            f"attachment; filename*=utf-8''{quoted}"
            if quoted != download_name
            else f'attachment; filename="{download_name}"'
        )
    return response


# ---- Info panel "Open" buttons: operator-configured commands (native runs) ----
#
# A browser cannot open a file on the machine that serves it, so these buttons
# only make sense where the viewer and the browser share that machine: a native
# run, not the Docker deployment, where the container has no desktop and the
# buttons would do nothing. Hence no implicit platform default (xdg-open / open /
# os.startfile would execute whatever a sender uploaded), a button exists only
# when the operator wrote the command for it, and only the master account can
# press it. The values are quoted for the shell and substituted in one pass, so
# a file name that spells a placeholder is never expanded a second time.

_MEDIA_COMMAND_PLACEHOLDER = re.compile(r"%(PATH|DIR|FILENAME)%", re.IGNORECASE)
# The command runs as the operator, on the operator's machine, so this is hygiene
# rather than a boundary: the archive's own credentials (and the phone number the
# project never logs) stay out of an environment a desktop opener has no use for.
_MEDIA_COMMAND_SECRET_KEYS = re.compile(
    r"PASSWORD|SECRET|TOKEN|API_HASH|PRIVATE_KEY|DATABASE_URL|WEBHOOK|TELEGRAM_PHONE", re.IGNORECASE
)


def _quote_media_command_value(value: str) -> str:
    """One shell word for a substituted path, on the shell shell=True actually runs."""
    if platform.system() == "Windows":
        # Always one double-quoted word: cmd.exe reads & | < > ^ as syntax in a
        # bare token and list2cmdline quotes only on whitespace. Inside quotes
        # only %NAME% is still expanded, and there is no escape for it, so a
        # name carrying '%' is refused; a quote cannot occur in a Windows name,
        # and a line break would end the command.
        if "%" in value or '"' in value or "\r" in value or "\n" in value:
            raise ValueError("character the command line cannot carry")
        return f'"{value}"'
    return shlex.quote(value)


def _render_media_command(template: str, file_path: Path) -> str:
    """The operator's template with %PATH%, %DIR% and %FILENAME% filled in."""
    values = {
        "PATH": _quote_media_command_value(str(file_path)),
        "DIR": _quote_media_command_value(str(file_path.parent)),
        "FILENAME": _quote_media_command_value(file_path.name),
    }
    return _MEDIA_COMMAND_PLACEHOLDER.sub(lambda match: values[match.group(1).upper()], template)


def _media_command_env() -> dict[str, str]:
    return {key: value for key, value in os.environ.items() if not _MEDIA_COMMAND_SECRET_KEYS.search(key)}


async def _launch_media_command(template: str, chat: ChatContext, media_key: str, *, inline_only: bool) -> dict:
    """Start the operator's command on an entitled media file; the process is not awaited.

    ``inline_only`` limits the file to the families the viewer renders inline
    (images, video, audio, PDF), less the .tgs sticker the viewer only draws:
    "Open" hands the file to an application, and a sender's ``.exe``,
    ``.command``, ``.desktop`` or archive must never be that file.
    Showing a folder reveals the file without running it, so it takes any type.
    """
    if not _media_root:
        raise HTTPException(status_code=404, detail="Media directory not configured")
    row = await _entitled_media_row(chat, media_key)
    relative = _media_relative_path(row.get("file_path"))
    resolved = _resolve_media_file(relative) if relative else None
    if resolved is None:
        raise HTTPException(status_code=404, detail="File not found")
    if inline_only and _inline_media_type(resolved.name) in (None, *_NOT_OPENABLE_MEDIA):
        raise HTTPException(status_code=415, detail="File type cannot be opened")
    try:
        command = _render_media_command(template, resolved)
    except ValueError:
        raise HTTPException(status_code=400, detail="File name cannot be passed to the command") from None
    try:
        # asyncio reaps the child, so nothing is left as a zombie; a new session
        # keeps a long-lived viewer app from dying with the server's signals.
        process = await asyncio.create_subprocess_shell(
            command,
            stdin=asyncio.subprocess.DEVNULL,
            stdout=asyncio.subprocess.DEVNULL,
            stderr=asyncio.subprocess.DEVNULL,
            start_new_session=True,
            env=_media_command_env(),
        )
    except OSError as e:
        logger.warning(f"Media open command failed to start ({type(e).__name__})")
        raise HTTPException(status_code=500, detail="Command failed to start") from e
    # A viewer app keeps running; a command that cannot start (a missing binary,
    # a bad flag) is gone within milliseconds, and that is worth saying.
    try:
        status = await asyncio.wait_for(process.wait(), timeout=0.5)
    except TimeoutError:
        return {"ok": True}
    if status != 0:
        logger.warning(f"Media open command exited with status {status}")
        raise HTTPException(status_code=500, detail=f"Command exited with status {status}")
    return {"ok": True}


@app.post("/media/open/{chat_ref}/{media_key}")
async def launch_media_file(
    media_key: str,
    chat: ChatContext = Depends(require_chat),
    user: UserContext = Depends(require_master),
):
    """Run MEDIA_OPEN_CMD on an entitled media file. 404 unless the operator configured it."""
    if not config.media_open_cmd:
        raise HTTPException(status_code=404, detail="Not configured")
    return await _launch_media_command(config.media_open_cmd, chat, media_key, inline_only=True)


@app.post("/media/open-path/{chat_ref}/{media_key}")
async def launch_media_folder(
    media_key: str,
    chat: ChatContext = Depends(require_chat),
    user: UserContext = Depends(require_master),
):
    """Run MEDIA_OPEN_PATH_CMD for an entitled media file. 404 unless the operator configured it."""
    if not config.media_open_path_cmd:
        raise HTTPException(status_code=404, detail="Not configured")
    return await _launch_media_command(config.media_open_path_cmd, chat, media_key, inline_only=False)


@app.get("/api/search/messages")
async def search_messages(
    q: str = Query(..., min_length=1, max_length=500),
    user: UserContext = Depends(require_auth),
    limit: int = Query(20, ge=1, le=100),
    offset: int = Query(0, ge=0, le=5000),
):
    """Message text across every chat the caller may see — the sidebar's Messages section.

    Word-prefix matching over the full-text index, newest first. Restricted
    viewers are filtered in SQL through the same ChatScope as the chat list
    and the tag view, so this route can never widen what a viewer sees. Each
    row names its chat the way the chat list does (title, or first/last name
    for a private chat) and addresses the jump by ref, never by id.
    """
    if not db:
        raise HTTPException(status_code=503, detail="Database not available")
    try:
        payload = await db.search_messages_global(
            q,
            scope=_chat_scope(user),
            limit=limit,
            offset=offset,
            fold_shared=True,
            # A hit through a transcript would tell a no-download login what the audio says.
            with_transcripts=not user.no_download,
        )
    except Exception as e:
        # Type name only: SQLAlchemy exception text can echo statement
        # parameters — the search text and the viewer's scope grants.
        logger.error(f"Error searching messages: {type(e).__name__}")
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")

    await _mask_unentitled_sender_accounts(payload["results"], user)
    avatar_urls = await _chat_avatar_urls(
        [
            (row.get("account_id"), row["chat_id"], row["chat_type"], row["chat_ref"], row.get("chat_avatar_photo_id"))
            for row in payload["results"]
        ],
        await _sender_source(user),
    )
    results = []
    for row, avatar_url in zip(payload["results"], avatar_urls, strict=True):
        results.append(
            {
                "id": row["id"],
                "date": row["date"],
                "text": row["text"],
                "sender_name": row["sender_name"],
                # Which archived account sent it, or null. The adapter derives
                # this and drops the sender id it came from.
                "sender_account_id": row["sender_account_id"],
                "is_deleted": row["is_deleted"],
                "topic_title": row["topic_title"],
                # "transcript" when only a voice transcript matched: the viewer
                # opens that bubble and marks the words there.
                "matched_in": row["matched_in"],
                "chat": {
                    "ref": row["chat_ref"],
                    "title": row["chat_title"],
                    "first_name": row["chat_first_name"],
                    "last_name": row["chat_last_name"],
                    "username": row["chat_username"],
                    "type": row["chat_type"],
                    "is_forum": row["chat_is_forum"],
                    "account_deleted_at": row.get("chat_account_deleted_at"),
                    "avatar_url": avatar_url,
                },
            }
        )
    return {
        "query": q,
        "limit": limit,
        "offset": offset,
        "has_more": payload["has_more"],
        "indexed": payload["indexed"],
        "total": payload.get("total", len(results)),
        # Counted on the first page only; later pages answer None.
        "total_capped": payload.get("total_capped", False),
        "results": results,
    }


@app.get("/", response_class=HTMLResponse)
async def read_root():
    """Serve the main application page.

    The default theme is baked in at serve time (a placeholder inside the
    boot script) because it must be known before first paint - fetching it
    from an API would flash the built-in palette first.
    """
    html = (templates_dir / "index.html").read_text(encoding="utf-8")
    html = html.replace("__VIEWER_DEFAULT_THEME__", VIEWER_DEFAULT_THEME)
    html = html.replace("__VIEWER_CHAT_BACKGROUND__", _chat_background_css(VIEWER_CHAT_BACKGROUND))
    html = html.replace("__VIEWER_MEDIA_OPEN__", json.dumps(_media_open_capabilities()))
    return HTMLResponse(
        html,
        headers={"Cache-Control": "no-store, no-cache, must-revalidate"},
    )


def _redacted_error_response(route_template: str, exc: Exception) -> JSONResponse:
    """Log an unhandled exception under the PII-redaction rule and build its response.

    Shared by RedactingErrorMiddleware (the normal path) and the FastAPI
    exception handler below (a defence-in-depth fallback) so BOTH emit the exact
    same redacted log line and the exact same 500/503 JSON body — the 503 split
    for DB-connection errors, 500 for everything else.

    Never the concrete path: a media URL is /media/<chat_id>/<file_id>_<the
    sender's document name>, so logging it logs a chat id and a person's file
    name. The route template is what an operator needs to find the endpoint,
    and it carries no identifiers. describe_exception keeps the same rule for
    the exception text (OSError stringifies with the offending path).
    """
    if _is_db_connection_error(exc):
        logger.error(f"Database connection error on {route_template}: {describe_exception(exc)}")
        return JSONResponse(status_code=503, content={"detail": "Database temporarily unavailable"})
    # exc_info is banned on this branch too: the log formatter ends a traceback
    # with the exception's own str() (and its __cause__/__context__ chain), and
    # non-OSError exceptions carry paths there — subprocess.TimeoutExpired /
    # CalledProcessError stringify with the full ffmpeg argv, which contains a
    # media path (a chat id and the sender's file name). describe_exception
    # already refuses those messages, so log only the frame list (file, line,
    # function, source text — never a runtime value): the crash site stays
    # diagnosable while nothing an exception smuggled in can reach the log.
    frames = "".join(traceback.format_tb(exc.__traceback__)).rstrip()
    detail = f"Unhandled error on {route_template}: {describe_exception(exc)}"
    logger.error(f"{detail}\n{frames}" if frames else detail)
    return JSONResponse(status_code=500, content={"detail": "Internal server error"})


class RedactingErrorMiddleware:
    """Handle unhandled exceptions at the ASGI layer, one level inside ServerErrorMiddleware.

    The exception handler below already logs a redacted line, but that alone is
    not enough. Starlette's ServerErrorMiddleware re-raises the exception after
    the handler returns (errors.py ends its except block with ``raise exc``), and
    uvicorn's ``run_asgi`` then logs "Exception in ASGI application" with exc_info
    UNCONDITIONALLY. That traceback ends with the exception's own str() — and a
    thumbnail failure raises subprocess.TimeoutExpired whose argv is the ffmpeg
    command, i.e. a media path carrying the chat id and the sender's file name.
    So the redaction has to happen where the exception can be STOPPED, not merely
    logged.

    Registered via app.add_middleware after every other middleware, this becomes
    the outermost user middleware: it wraps the whole app yet still sits inside
    ServerErrorMiddleware (Starlette forces that one outermost). It catches the
    unhandled exception first, logs the identical redacted line, sends the
    identical 500/503 JSON response, and does NOT re-raise. ServerErrorMiddleware
    and uvicorn therefore never see the exception, so no traceback can leak.

    A failure after the response has started (a streaming FileResponse that dies
    mid-body) cannot be answered with a clean JSON body, so it is re-raised and
    behaves exactly as before; the assigned exploit raises before the response
    starts and is fully handled here.
    """

    def __init__(self, app: ASGIApp) -> None:
        self.app = app

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        if scope["type"] != "http":
            await self.app(scope, receive, send)
            return

        response_started = False

        async def send_wrapper(message: Message) -> None:
            nonlocal response_started
            if message["type"] == "http.response.start":
                response_started = True
            await send(message)

        try:
            await self.app(scope, receive, send_wrapper)
        except Exception as exc:
            if response_started:
                raise
            route_template = getattr(scope.get("route"), "path", None) or "unrouted request"
            response = _redacted_error_response(route_template, exc)
            await response(scope, receive, send)


# Added last, so it is the OUTERMOST user middleware: it wraps CORS and the
# security-headers middleware and sits just inside ServerErrorMiddleware, which
# lets it catch and answer an unhandled exception before ServerErrorMiddleware
# can re-raise it into uvicorn (where the traceback would leak the media path).
app.add_middleware(RedactingErrorMiddleware)


@app.exception_handler(Exception)
async def unhandled_exception_handler(request: Request, exc: Exception):
    """Fallback 500/503 handler for any path that bypasses the middleware.

    RedactingErrorMiddleware is what catches in the normal path (so uvicorn never
    logs the traceback); this handler stays registered so the same redacted-log +
    503-for-DB / 500-for-everything-else contract still holds for any code that
    reaches ServerErrorMiddleware directly.
    """
    route_template = getattr(request.scope.get("route"), "path", None) or "unrouted request"
    return _redacted_error_response(route_template, exc)


@app.get("/api/health")
async def health_check():
    """Health check endpoint for monitoring and Docker healthchecks."""
    result = {"status": "ok"}
    if db:
        try:
            await db.get_chat_count()
            result["database"] = "connected"
        except Exception:
            result["database"] = "unreachable"
            result["status"] = "degraded"
            return JSONResponse(status_code=503, content=result)
    return result


@app.get("/api/auth/check")
async def check_auth(request: Request, auth_cookie: str | None = Cookie(default=None, alias=AUTH_COOKIE_NAME)):
    """Check current authentication status. Returns role and username if authenticated."""
    # Trusted proxy header — if header present, user is authenticated by the proxy
    if _PROXY_AUTH_ENABLED:
        proxy_user = request.headers.get(AUTH_PROXY_HEADER, "").strip()
        if proxy_user:
            try:
                user_ctx = await _resolve_proxy_user(proxy_user)
                return {
                    "authenticated": True,
                    "auth_required": True,
                    "role": user_ctx.role,
                    "username": user_ctx.username,
                    "no_download": user_ctx.no_download,
                    "proxy_auth": True,
                }
            except HTTPException:
                return {"authenticated": False, "auth_required": True}

    if not AUTH_ENABLED and not _PROXY_AUTH_ENABLED:
        if ALLOW_ANONYMOUS_VIEWER:
            return {
                "authenticated": True,
                "auth_required": False,
                "role": "viewer",
                "username": "anonymous",
                "no_download": False,
            }
        return {"authenticated": False, "auth_required": True, "setup_required": True}

    # Same rule as _resolve_user_context: with proxy auth only, a session
    # cookie is not a login. Reporting it as one here while every other route
    # answered 401 made the page reload itself without end.
    if not AUTH_ENABLED:
        return {"authenticated": False, "auth_required": True}

    signed_out = {"authenticated": False, "auth_required": True, "oidc_enabled": _oidc_active()}
    if not auth_cookie:
        return signed_out

    session = await _resolve_session(auth_cookie)
    if not session:
        return signed_out
    if time.time() - session.created_at > AUTH_SESSION_SECONDS:
        # Same rule as _resolve_user_context: whoever expires the session owns
        # closing the sockets it admitted.
        _sessions.pop(auth_cookie, None)
        await ws_manager.close_for(session_keys=(auth_cookie,))
        return signed_out

    return {
        "authenticated": True,
        "auth_required": True,
        "role": session.role,
        "username": session.username,
        "no_download": session.no_download,
    }


@app.post("/api/login")
async def login(request: Request):
    """Authenticate user (master via env vars or viewer via DB accounts)."""
    if not AUTH_ENABLED:
        if ALLOW_ANONYMOUS_VIEWER:
            return JSONResponse({"success": True, "message": "Auth disabled by explicit opt-in"})
        raise HTTPException(status_code=503, detail="Viewer authentication is not configured")

    client_ip = _get_client_ip(request)

    if not _check_rate_limit(client_ip):
        raise HTTPException(status_code=429, detail="Too many login attempts. Try again later.")

    try:
        data = await request.json()
        username = data.get("username", "").strip()
        password = data.get("password", "").strip()
    except Exception:
        raise HTTPException(status_code=400, detail="Invalid request")

    if not username or not password:
        raise HTTPException(status_code=400, detail="Username and password required")

    _record_login_attempt(client_ip)
    user_agent = request.headers.get("user-agent", "")[:500]

    # 1. Check DB viewer accounts first
    _db_reachable = True
    viewer = None
    if db:
        try:
            viewer = await db.get_viewer_by_username(username)
        except Exception as e:
            logger.warning(f"Database unavailable during login, falling back to env credentials: {e}")
            _db_reachable = False
            viewer = None

        if viewer and viewer["is_active"]:
            # 600k-round PBKDF2: off the event loop, or one login attempt stalls
            # every other request, WebSocket frame and health check on the way.
            if await asyncio.to_thread(_verify_password, password, viewer["salt"], viewer["password_hash"]):
                # v8.0.0 grant columns only; an unreadable grant logs the viewer
                # in with the EMPTY grant (sees nothing) — fail-closed without
                # turning a data problem into a login oracle.
                allowed_accounts, allowed_chat_refs = _grants_from_row(viewer)

                viewer_no_download = bool(viewer.get("no_download", 0))
                token = await _create_session(
                    username,
                    "viewer",
                    allowed_accounts=allowed_accounts,
                    allowed_chat_refs=allowed_chat_refs,
                    no_download=viewer_no_download,
                )
                response = JSONResponse({"success": True, "role": "viewer", "username": username})
                response.set_cookie(
                    key=AUTH_COOKIE_NAME,
                    value=token,
                    httponly=True,
                    secure=_get_secure_cookies(request),
                    samesite="lax",
                    max_age=AUTH_SESSION_SECONDS,
                )
                # Not a single sign-on session: drop a marker an earlier SSO login left,
                # or logout would send this user to the provider.
                response.delete_cookie(OIDC_SESSION_COOKIE_NAME, path="/api/logout")

                try:
                    await db.create_audit_log(
                        username=username,
                        role="viewer",
                        action="login_success",
                        endpoint="/api/login",
                        ip_address=client_ip,
                        user_agent=user_agent,
                    )
                except Exception:
                    logger.warning(f"Failed to write audit log for viewer login: {username}")
                return response

    # 2. Fall back to master env var credentials
    viewer_only = request.headers.get("x-viewer-only", "").lower() == "true"
    if secrets.compare_digest(username, VIEWER_USERNAME) and secrets.compare_digest(password, VIEWER_PASSWORD):
        if viewer_only:
            raise HTTPException(status_code=401, detail="Invalid credentials")
        token = await _create_session(username, "master")
        response = JSONResponse({"success": True, "role": "master", "username": username})
        response.set_cookie(
            key=AUTH_COOKIE_NAME,
            value=token,
            httponly=True,
            secure=_get_secure_cookies(request),
            samesite="lax",
            max_age=AUTH_SESSION_SECONDS,
        )
        # Not a single sign-on session: drop a marker an earlier SSO login left,
        # or logout would send this user to the provider.
        response.delete_cookie(OIDC_SESSION_COOKIE_NAME, path="/api/logout")

        try:
            if db:
                await db.create_audit_log(
                    username=username,
                    role="master",
                    action="login_success",
                    endpoint="/api/login",
                    ip_address=client_ip,
                    user_agent=user_agent,
                )
        except Exception:
            logger.warning(f"Failed to write audit log for master login: {username}")
        return response

    # Failed login — if DB was unreachable, viewer accounts couldn't be checked
    if not _db_reachable:
        raise HTTPException(status_code=503, detail="Database temporarily unavailable, please try again later")

    # Without an active viewer of this name nothing was hashed yet. Do the same
    # work, or the response time would tell which names exist.
    if not (viewer and viewer["is_active"]):
        await asyncio.to_thread(_verify_password, password, "", "")

    try:
        if db:
            await db.create_audit_log(
                username=username or "(empty)",
                role="unknown",
                action="login_failed",
                endpoint="/api/login",
                ip_address=client_ip,
                user_agent=user_agent,
            )
    except Exception:
        logger.warning(f"Failed to write audit log for failed login: {username}")
    raise HTTPException(status_code=401, detail="Invalid credentials")


# Marks a browser whose session came from single sign-on; read only by /api/logout.
OIDC_SESSION_COOKIE_NAME = "oidc_session"


def _oidc_active() -> bool:
    return OIDC_CONFIG is not None and AUTH_ENABLED


async def _resolve_oidc_user(cfg: oidc.OIDCConfig, identity: str) -> UserContext:
    """Map a verified OIDC identity onto a viewer account.

    Master only for an identity in OIDC_ADMIN_USERS or one OIDC_USER_MAP points
    at VIEWER_USERNAME. An unmapped identity may only reach an account OIDC
    itself created: it can never adopt a password account, the master's name,
    a proxy admin or "anonymous" just by spelling it. Only an operator-written
    OIDC_USER_MAP entry attaches a person to an existing account.
    """
    mapped = cfg.user_map.get(identity)
    if mapped is not None and mapped.lower() == VIEWER_USERNAME.lower():
        # Keep the configured spelling so push liveness (_configured_principals) recognises the session.
        return UserContext(username=VIEWER_USERNAME, role="master")
    if identity in cfg.admin_users:
        return UserContext(username=identity, role="master")

    name = mapped or identity
    if mapped is None:
        # OIDC_USER_MAP targets belong to the mapped person: an unmapped identity
        # spelling one would otherwise share (or squat) that account.
        reserved = {
            VIEWER_USERNAME.lower(),
            "anonymous",
            *(u.lower() for u in AUTH_PROXY_ADMIN_USERS),
            *(v.lower() for v in cfg.user_map.values()),
        }
        # "token:" names belong to share-link sessions, which are evicted,
        # ended and push-checked by that name.
        if name.lower() in reserved or name.lower().startswith("token:"):
            raise HTTPException(status_code=403, detail="This identity is not allowed to sign in")
        if db:
            existing = await db.get_viewer_by_username(name)
            # created_by alone is not proof: a master named "oidc" stamps its
            # password accounts the same way, and a password can be set later.
            if existing and (existing.get("created_by") != "oidc" or existing.get("password_hash")):
                raise HTTPException(status_code=403, detail="This identity is not allowed to sign in")
    return await _resolve_proxy_user(name, admin_users=(), default_access=cfg.default_access, created_by="oidc")


def _sso_error_redirect(code: str) -> RedirectResponse:
    """Send a failed SSO navigation back to the login form with a fixed error code, never provider text."""
    response = RedirectResponse(f"/?sso_error={code}", status_code=302)
    response.delete_cookie(oidc.STATE_COOKIE_NAME, path="/api/oidc")
    return response


@app.get("/api/oidc/login")
async def oidc_login(request: Request):
    """Start single sign-on: redirect to the provider with a signed state cookie."""
    if not _oidc_active():
        raise HTTPException(status_code=404, detail="Single sign-on is not configured")
    client_ip = _get_client_ip(request)
    if not _check_rate_limit(client_ip):
        return _sso_error_redirect("rate_limited")

    try:
        meta = await oidc.discover(OIDC_CONFIG)
    except oidc.OIDCError as e:
        # Counted only on failure, so a shared address is never locked out by healthy SSO starts.
        _record_login_attempt(client_ip)
        logger.warning(f"OIDC discovery failed: {e}")
        return _sso_error_redirect("provider_unavailable")

    login_state = oidc.new_login_state()
    response = RedirectResponse(oidc.authorize_url(meta, OIDC_CONFIG, login_state), status_code=302)
    response.set_cookie(
        key=oidc.STATE_COOKIE_NAME,
        value=oidc.sign_state(
            OIDC_CONFIG.client_secret, login_state["state"], login_state["nonce"], login_state["verifier"]
        ),
        httponly=True,
        secure=_get_secure_cookies(request),
        samesite="lax",
        max_age=oidc.STATE_TTL_SECONDS,
        path="/api/oidc",
    )
    return response


@app.get("/api/oidc/callback")
async def oidc_callback(
    request: Request,
    code: str | None = None,
    state: str | None = None,
    error: str | None = None,
    state_cookie: str | None = Cookie(default=None, alias=oidc.STATE_COOKIE_NAME),
):
    """Finish single sign-on: check state, trade the code, then start a normal viewer session."""
    if not _oidc_active():
        raise HTTPException(status_code=404, detail="Single sign-on is not configured")
    client_ip = _get_client_ip(request)
    user_agent = request.headers.get("user-agent", "")[:500]
    if not _check_rate_limit(client_ip):
        return _sso_error_redirect("rate_limited")

    async def _refuse(code: str, who: str = "(oidc)") -> RedirectResponse:
        _record_login_attempt(client_ip)
        try:
            if db:
                await db.create_audit_log(
                    username=who,
                    role="unknown",
                    action="login_failed",
                    endpoint="/api/oidc/callback",
                    ip_address=client_ip,
                    user_agent=user_agent,
                )
        except Exception:
            logger.warning("Failed to write audit log for failed OIDC login")
        return _sso_error_redirect(code)

    if error:
        return await _refuse("cancelled")

    pending = oidc.verify_state(OIDC_CONFIG.client_secret, state_cookie)
    if not pending or not code or not state or not secrets.compare_digest(state.encode(), pending["state"].encode()):
        return await _refuse("expired")

    try:
        meta = await oidc.discover(OIDC_CONFIG)
        id_token = await oidc.exchange_code(meta, OIDC_CONFIG, code, pending["verifier"])
        claims = oidc.validate_id_token(id_token, OIDC_CONFIG.issuer, OIDC_CONFIG, pending["nonce"])
        identity = oidc.identity_from_claims(claims, OIDC_CONFIG)
    except oidc.OIDCError as e:
        logger.warning(f"OIDC login failed from {client_ip}: {e}")
        return await _refuse("invalid_token")

    try:
        user = await _resolve_oidc_user(OIDC_CONFIG, identity)
    except HTTPException as e:
        logger.warning("OIDC login refused for a configured identity")
        return await _refuse("disabled" if e.detail == "Account disabled" else "refused", identity)
    except Exception as e:
        # A database outage or a race between two first logins: back to the
        # login form like every other SSO failure, never a raw 500.
        logger.warning(f"OIDC login failed while resolving the account ({type(e).__name__})")
        return await _refuse("unavailable", identity)
    # Same rule as the password login: a viewer-only route never mints a master session.
    if user.role == "master" and request.headers.get("x-viewer-only", "").lower() == "true":
        return await _refuse("refused", identity)

    token = await _create_session(
        user.username,
        user.role,
        allowed_accounts=user.allowed_accounts,
        allowed_chat_refs=user.allowed_chat_refs,
        no_download=user.no_download,
    )
    response = RedirectResponse("/", status_code=302)
    response.set_cookie(
        key=AUTH_COOKIE_NAME,
        value=token,
        httponly=True,
        secure=_get_secure_cookies(request),
        samesite="lax",
        max_age=AUTH_SESSION_SECONDS,
    )
    # Marks this browser's session as single sign-on, so logout knows to end
    # the provider's session too. It carries nothing secret.
    response.set_cookie(
        key=OIDC_SESSION_COOKIE_NAME,
        value="1",
        httponly=True,
        secure=_get_secure_cookies(request),
        samesite="lax",
        max_age=AUTH_SESSION_SECONDS,
        path="/api/logout",
    )
    response.delete_cookie(oidc.STATE_COOKIE_NAME, path="/api/oidc")
    try:
        if db:
            await db.create_audit_log(
                username=user.username,
                role=user.role,
                action="login_success",
                endpoint="/api/oidc/callback",
                ip_address=client_ip,
                user_agent=user_agent,
            )
    except Exception:
        logger.warning("Failed to write audit log for OIDC login")
    return response


# Sent when this browser's session ends, so the copies of archive files it
# kept are dropped at once rather than waiting to be refused on their next
# revalidation. "cache" empties the HTTP cache only: the service worker, its
# push registration, cookies and localStorage stay (those are "storage" and
# "cookies"), and the service worker keeps nothing in Cache Storage. The only
# cost is that the static assets download again on the next visit. Browsers
# apply it over HTTPS only; GATED_MEDIA_CACHE_CONTROL is what holds everywhere.
LOGOUT_CLEAR_SITE_DATA = '"cache"'


async def _provider_logout_url() -> str | None:
    """Where to send the browser to end the provider's session, or None."""
    if not _oidc_active():
        return None
    try:
        meta = await oidc.discover(OIDC_CONFIG)
    except oidc.OIDCError as e:
        logger.warning(f"OIDC discovery failed at logout: {e}")
        return None
    return oidc.end_session_url(meta, OIDC_CONFIG)


@app.post("/api/logout")
async def logout(
    request: Request,
    auth_cookie: str | None = Cookie(default=None, alias=AUTH_COOKIE_NAME),
    oidc_session: str | None = Cookie(default=None, alias=OIDC_SESSION_COOKIE_NAME),
):
    """Invalidate current session and clear cookie.

    Logout revokes the BROWSER's channels, not the account's: this session's
    sockets are closed and this user's push subscriptions are deleted, while
    the user's other sessions stay live. A single sign-on session also gets
    the provider's logout URL back, so the next SSO click asks for credentials
    again instead of signing the same person straight back in.
    """
    if auth_cookie:
        session = _sessions.pop(auth_cookie, None)
        await ws_manager.close_for(session_keys=(auth_cookie,))
        if db:
            # Always attempt DB delete (session may exist in DB but not in memory cache)
            try:
                if not session:
                    row = await db.get_session(auth_cookie)
                    if row:
                        session = SessionData(username=row["username"], role=row["role"])
                await db.delete_session(auth_cookie)
            except Exception:
                pass
            if session:
                await db.create_audit_log(
                    username=session.username,
                    role=session.role,
                    action="logout",
                    endpoint="/api/logout",
                    ip_address=request.client.host if request.client else None,
                )
        if session:
            await _purge_push_subscriptions(session.username)

    body: dict[str, object] = {"success": True}
    if auth_cookie and oidc_session and (logout_url := await _provider_logout_url()):
        body["logout_url"] = logout_url
    response = JSONResponse(body)
    response.delete_cookie(AUTH_COOKIE_NAME)
    if oidc_session:
        response.delete_cookie(OIDC_SESSION_COOKIE_NAME, path="/api/logout")
    if auth_cookie:
        # Only a logout that carried a session cookie empties the cache. The
        # cookie is SameSite=Lax, so another site's POST arrives without it
        # and cannot wipe the viewer's cache on demand.
        response.headers["Clear-Site-Data"] = LOGOUT_CLEAR_SITE_DATA
    return response


# ============================================================================
# Share Token Authentication (v7.2.0)
# ============================================================================


@app.post("/auth/token")
async def auth_via_token(request: Request):
    """Authenticate using a share token. Creates a session scoped to the token's allowed chats."""
    if not db:
        raise HTTPException(status_code=500, detail="Database not available")

    client_ip = _get_client_ip(request)

    if not _check_rate_limit(client_ip):
        raise HTTPException(status_code=429, detail="Too many attempts. Try again later.")

    try:
        data = await request.json()
        plaintext_token = data.get("token", "").strip()
    except Exception:
        raise HTTPException(status_code=400, detail="Invalid request")

    if not plaintext_token:
        raise HTTPException(status_code=400, detail="Token required")

    _record_login_attempt(client_ip)

    token_record = await db.verify_viewer_token(plaintext_token)
    if not token_record:
        await db.create_audit_log(
            username="(token)",
            role="token",
            action="token_auth_failed",
            endpoint="/auth/token",
            ip_address=client_ip,
        )
        raise HTTPException(status_code=401, detail="Invalid or expired token")

    # v8.0.0 grant columns only; an unreadable grant authenticates into the
    # EMPTY grant (sees nothing). The legacy allowed_chat_ids is never read.
    allowed_accounts, allowed_chat_refs = _grants_from_row(token_record)

    token_no_download = bool(token_record.get("no_download", 0))
    token_label = token_record.get("label") or f"token:{token_record['id']}"
    session_token = await _create_session(
        username=f"token:{token_label}",
        role="token",
        allowed_accounts=allowed_accounts,
        allowed_chat_refs=allowed_chat_refs,
        no_download=token_no_download,
        source_token_id=token_record["id"],
    )

    response = JSONResponse(
        {
            "success": True,
            "role": "token",
            "username": f"token:{token_label}",
            "no_download": token_no_download,
        }
    )
    response.set_cookie(
        key=AUTH_COOKIE_NAME,
        value=session_token,
        httponly=True,
        secure=_get_secure_cookies(request),
        samesite="lax",
        max_age=AUTH_SESSION_SECONDS,
    )
    # Not a single sign-on session: drop a marker an earlier SSO login left,
    # or logout would send this user to the provider.
    response.delete_cookie(OIDC_SESSION_COOKIE_NAME, path="/api/logout")

    await db.create_audit_log(
        username=f"token:{token_label}",
        role="token",
        action="token_auth_success",
        endpoint="/auth/token",
        ip_address=client_ip,
    )

    return response


# One directory read per avatars/ subfolder, reused until that folder changes:
# {directory: (directory mtime, {id: [filenames]})}. A glob per id scandirs the
# whole folder every time, so a page of 50 senders cost 50 full directory scans
# on the event loop; a lookup now costs one stat of the folder.
_avatar_dir_index: dict[str, tuple[int, dict[int, list[str]]]] = {}


def _avatar_dir_listing(avatar_dir: str, force: bool = False) -> dict[int, list[str]]:
    """Map {id: [avatar filenames]} for one avatars/ subfolder.

    Cached against the directory's own mtime, which changes whenever a file is
    added or removed there — so a newly downloaded avatar is picked up on the
    next request without a timer, and nothing can serve a listing for a folder
    that has since changed.
    """
    try:
        stamp = os.stat(avatar_dir).st_mtime_ns
    except OSError:
        _avatar_dir_index.pop(avatar_dir, None)
        return {}

    cached = _avatar_dir_index.get(avatar_dir)
    if cached is not None and cached[0] == stamp and not force:
        return cached[1]

    listing: dict[int, list[str]] = {}
    try:
        with os.scandir(avatar_dir) as entries:
            for entry in entries:
                if not entry.name.endswith(".jpg"):
                    continue
                # "{id}_{photo_id}.jpg" and the legacy "{id}.jpg" both key on id.
                try:
                    avatar_id = int(entry.name[:-4].split("_", 1)[0])
                except ValueError:
                    continue
                listing.setdefault(avatar_id, []).append(entry.name)
    except OSError:
        return {}

    _avatar_dir_index[avatar_dir] = (stamp, listing)
    return listing


def _newest_avatar_file(avatar_dir: str, names: list[str] | None) -> str | None:
    """Most recently modified of the candidate files that are still on disk."""
    newest_name: str | None = None
    newest_mtime: float | None = None
    for name in names or ():
        try:
            mtime = os.path.getmtime(os.path.join(avatar_dir, name))
        except OSError:
            continue  # deleted since the folder was read
        if newest_mtime is None or mtime > newest_mtime:
            newest_name, newest_mtime = name, mtime
    return newest_name


def _find_avatar_path(chat_id: int, chat_type: str, photo_id: int | None = None) -> str | None:
    """Find avatar file path for a chat.

    Avatar files are stored as: {chat_id}_{photo_id}.jpg
    For groups/channels, chat_id is negative (marked ID format).

    The folder is shared by every account, and two accounts can see different
    photos for one user (a photo set for a contact is visible to the account
    that set it only). ``photo_id`` is the one the reading account recorded
    (migration 029); its file wins when present, else the newest file does.
    """
    # Determine folder: 'chats' for groups/channels, 'users' for private
    avatar_folder = "users" if chat_type == "private" else "chats"
    avatar_dir = os.path.join(config.media_path, "avatars", avatar_folder)

    candidates = _avatar_dir_listing(avatar_dir).get(chat_id)
    if photo_id is not None and candidates:
        wanted = f"{chat_id}_{photo_id}.jpg"
        if wanted in candidates and os.path.exists(os.path.join(avatar_dir, wanted)):
            return f"avatars/{avatar_folder}/{wanted}"
    avatar_file = _newest_avatar_file(avatar_dir, candidates)
    if avatar_file is None and candidates:
        # Every candidate has vanished — re-read the folder once and retry, so a
        # deletion is never served from a listing that outlived it.
        avatar_file = _newest_avatar_file(avatar_dir, _avatar_dir_listing(avatar_dir, force=True).get(chat_id))

    if avatar_file:
        return f"avatars/{avatar_folder}/{avatar_file}"

    return None


def _exact_avatar_path(chat_id: int, chat_type: str, photo_id: int) -> str | None:
    """The file for ``photo_id``, or None; never another photo's file.

    Kept out of ``_avatar_cache`` on purpose: that cache answers the default
    lookup, and an explicit request must neither read nor write it.
    """
    avatar_folder = "users" if chat_type == "private" else "chats"
    avatar_dir = os.path.join(config.media_path, "avatars", avatar_folder)
    wanted = f"{chat_id}_{photo_id}.jpg"
    candidates = _avatar_dir_listing(avatar_dir).get(chat_id) or ()
    if wanted in candidates and os.path.exists(os.path.join(avatar_dir, wanted)):
        return f"avatars/{avatar_folder}/{wanted}"
    return None


# Cache avatar paths to avoid repeated filesystem lookups
_avatar_cache: dict[tuple[int, int | None], str | None] = {}
_avatar_cache_time: datetime | None = None
AVATAR_CACHE_TTL_SECONDS = 300  # 5 minutes


def _encode_media_key(media_key: str) -> str:
    """Percent-encode a URL media key. The key is ``{message_id}_{type}`` — both
    server-minted — but the single rule keeps every /media/ URL builder safe
    even if a type ever grows a reserved character."""
    return quote(media_key, safe="")


def _chat_avatar_url(
    chat_id: int | None,
    chat_type: str | None,
    ref: str | None,
    photo_id: int | None = None,
    *,
    seen_removed: bool = False,
) -> str | None:
    """Ref-addressed avatar URL when an avatar is cached, else None.

    The avatar bytes route re-resolves at serve time; this only decides whether
    the viewer renders an <img> at all. Any lookup failure reads as "no avatar"
    rather than failing the row it decorates. ``photo_id`` is the id this
    account recorded, so the existence check looks at the same file the bytes
    route serves first; ``seen_removed`` says the account's newest sighting is
    a removal, which the bytes route answers with 404, so no URL is advertised.
    """
    if chat_id is None or not ref or seen_removed:
        return None
    try:
        return f"/media/avatar/{ref}" if _get_cached_avatar_path(chat_id, chat_type or "private", photo_id) else None
    except Exception as e:
        # Type name only: an OSError's text carries the chat-derived path.
        logger.error(f"Error finding avatar for a chat: {type(e).__name__}")
        return None


def _get_cached_avatar_path(chat_id: int, chat_type: str, photo_id: int | None = None) -> str | None:
    """Get avatar path with caching (keyed on the preferred photo id too)."""
    global _avatar_cache, _avatar_cache_time

    # Invalidate cache if too old
    if _avatar_cache_time and (datetime.utcnow() - _avatar_cache_time).total_seconds() > AVATAR_CACHE_TTL_SECONDS:
        _avatar_cache.clear()
        _avatar_cache_time = None

    # Check cache
    key = (chat_id, photo_id)
    if key in _avatar_cache:
        return _avatar_cache[key]

    # Lookup and cache. A preferred photo whose file is not on disk yet (the
    # backup records the id before it downloads the file) resolved to the
    # fallback; do not pin that under the new id, or the real photo waits out
    # the TTL after it lands.
    avatar_path = _find_avatar_path(chat_id, chat_type, photo_id)
    if photo_id is None or (avatar_path is not None and avatar_path.endswith(f"/{chat_id}_{photo_id}.jpg")):
        _avatar_cache[key] = avatar_path
    if _avatar_cache_time is None:
        _avatar_cache_time = datetime.utcnow()

    return avatar_path


async def _sender_accounts_visible_to(user: UserContext) -> set[int] | None:
    """The accounts this principal may be told about, or None for no restriction.

    The account grant decides when there is one. A principal narrowed by chat
    refs instead — a share token is always one — has no account grant at all,
    so the accounts it may hear about are the ones that actually hold chats it
    can see. That is the rule ``/api/accounts`` already applies, read the same
    way, so the two can never disagree about which identities exist for this
    reader.

    ``DISPLAY_CHAT_IDS`` is deliberately not part of it, exactly as on that
    endpoint: it is the operator's own filter, not a statement about who the
    reader is.
    """
    if user.allowed_accounts is not None:
        return user.allowed_accounts
    if user.allowed_chat_refs is None:
        return None
    return await db.get_visible_account_ids(ChatScope.build(refs=user.allowed_chat_refs))


async def _mask_unentitled_sender_accounts(rows: list, user: UserContext) -> None:
    """Drop ``sender_account_id`` for accounts this principal may not see.

    The adapter answers factually — which archived account sent this row — and
    whether THIS reader may be told lives here, with every other entitlement
    decision. A restricted reader sees the other account's messages exactly as
    it did before 8.12: an ordinary participant's, on the left, with a name and
    no chip. It never learns that a second identity exists, and it cannot claim
    the message as its own.
    """
    if not rows:
        return
    visible = await _sender_accounts_visible_to(user)
    if visible is None:
        return
    for row in rows:
        if isinstance(row, dict) and row.get("sender_account_id") not in visible:
            row["sender_account_id"] = None


async def _sender_photos(messages: list, chat: ChatContext, senders: SenderSource) -> Callable[[int, str], str | None]:
    """``(sender_id, kind) -> photo file`` for one page of ``chat``'s messages."""
    if senders is SenderSource.ARCHIVE:
        return _get_cached_avatar_path
    wanted = set()
    for message in messages:
        sender_id = message.get("sender_id") if isinstance(message, dict) else None
        if kind := _sender_avatar_kind(sender_id, chat):
            wanted.add((chat.account_id, sender_id, kind))
    paths = await _recorded_avatar_paths(wanted)
    return lambda sender_id, _kind: paths.get((chat.account_id, sender_id))


def _attach_message_payload_urls(messages: list, chat: ChatContext, photo_of: Callable[[int, str], str | None]) -> None:
    """Give message payloads their ref-addressed URLs; no chat id survives in any URL.

    - ``media.id`` is rewritten from the storage key to the chat-free URL key
      ``{message_id}_{type}`` (the ref in the route scopes it), and ``media.url``
      is added — the viewer must build no /media/ URL from file_path anymore.
    - ``sender_avatar_url`` becomes ``/media/avatar/{ref}/{message_id}``, present
      only when the sender's avatar file is already on disk. A group that is
      the sender of its own message takes its chat avatar. A member avatar
      exists only when a prior backup happened to download it (proactive
      download stays deferred — flood-sensitive); the initials circle is the
      always-available render, a served file is a bonus. ``photo_of`` finds the
      file (``_sender_photos``).
    """
    for message in messages:
        if not isinstance(message, dict):
            continue
        if "raw_data" in message:
            message["raw_data"] = _with_string_document_ids(message["raw_data"])
        sender_id = message.get("sender_id")
        kind = _sender_avatar_kind(sender_id, chat)
        message["sender_avatar_url"] = (
            f"/media/avatar/{chat.ref}/{message.get('id')}" if kind and photo_of(sender_id, kind) else None
        )
        media = message.get("media")
        if not isinstance(media, dict):
            continue
        _attach_media_url(media, message.get("id"), chat.ref)


def _attach_media_url(media: dict, message_id: object, chat_ref: str) -> None:
    """Rewrite a nested media row's storage id to its URL key and add its ``url``."""
    # Media.type is nullable, so a key is not always constructible. Blank the
    # id rather than leaving the storage key: passing it through is what put
    # the chat id in front of the browser (and back in a cursor query string),
    # which _attach_message_payload_urls promises never happens.
    media_key = _url_media_key(message_id, media.get("type"))
    storage_id = media.get("id")
    media["id"] = media_key
    # A metadata-only kind (a location, a contact, a poll, ...) has no file.
    # Rows written by older releases still carry a path to an empty
    # placeholder; it gets no URL, so the viewer draws the card instead. The
    # one file such a row can hold is a location's map picture, which the
    # card draws on top (``is_map_preview_name``).
    if (
        media_key
        and (media.get("type") not in METADATA_ONLY_MEDIA_TYPES or is_map_preview_name(media.get("file_name")))
        and _media_relative_path(media.get("file_path"))
    ):
        media["url"] = _current_media_url(chat_ref, media_key, storage_id)
    else:
        media["url"] = None


# The nested media fields a live frame passes on: the messages API's row.
# Anything else the writer sent (chat id, Telegram's file id, hashes) stays out.
_FRAME_MEDIA_FIELDS = (
    "id",
    "type",
    "file_path",
    "file_name",
    "file_size",
    "mime_type",
    "width",
    "height",
    "duration",
    "skip_reason",
    "downloaded",
)


def _frame_media(media: dict, message_id: object, chat_ref: str) -> tuple[dict, dict]:
    """A live frame's nested media as the messages API returns it: for a full login, and for a no-download one.

    The same rules as ``_attach_message_payload_urls`` and
    ``_strip_original_media_paths``: the storage id becomes the URL key, the
    URL is ref-addressed with the ``?v=`` cache key of media an edit replaced,
    and a login whose downloads are off gets no URL and no path.
    """
    shaped = {key: media.get(key) for key in _FRAME_MEDIA_FIELDS}
    if shaped["downloaded"] is not None:
        shaped["downloaded"] = bool(shaped["downloaded"])  # a database row's 0 or 1, as the API's false or true
    _attach_media_url(shaped, message_id, chat_ref)
    no_download = {"media": dict(shaped)}
    _strip_original_media_paths([no_download])
    return shaped, no_download["media"]


@app.get("/api/accounts")
async def get_accounts(user: UserContext = Depends(require_auth)):
    """The accounts this principal may see, as ``{"id", "label"}`` (8.12).

    The viewer needs a name for every account id it renders — chat badges,
    the chat header, the admin grant editor — and before this route there was
    no way to turn an account id into anything but the digit itself.

    The payload is id plus label only: ``accounts.telegram_user_id`` is PII and
    never leaves the database, while the label is operator-chosen text from
    ``TG_ACCOUNT_<N>_LABEL``. An account whose label was never set answers
    ``account <id>`` rather than a blank chip.

    Two grants narrow the list, and a label is worth protecting because an
    operator names accounts after people:

    * ``allowed_accounts`` — the same grant that narrows the chat list. ``None``
      restricts nothing.
    * ``allowed_chat_refs`` — a share token, or a viewer granted a handful of
      chats, is told only about the accounts those chats actually live in. A
      ref grant with no account grant would otherwise hand an outsider the name
      of every identity in the archive.

    ``DISPLAY_CHAT_IDS`` deliberately does NOT narrow this. It is the operator's
    own filter, and the admin grant editor reads this route: an account whose
    chats are all filtered out must still be grantable.
    """
    if not db:
        raise HTTPException(status_code=503, detail="Database not available")
    try:
        rows = await db.get_accounts()
        visible = None
        if user.allowed_chat_refs is not None:
            visible = await db.get_visible_account_ids(ChatScope.build(refs=user.allowed_chat_refs))
    except Exception as e:
        logger.error(f"Error fetching accounts: {type(e).__name__}")
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")
    allowed = user.allowed_accounts
    return {
        "accounts": [
            {"id": row["id"], "label": row["label"] or f"account {row['id']}"}
            for row in rows
            if (allowed is None or row["id"] in allowed) and (visible is None or row["id"] in visible)
        ]
    }


@app.get("/api/chats")
async def get_chats(
    user: UserContext = Depends(require_auth),
    limit: int = Query(50, ge=1, le=1000, description="Number of chats to return"),
    offset: int = Query(0, ge=0, description="Offset for pagination"),
    search: str = Query(None, description="Search query for chat names/usernames"),
    archived: bool | None = Query(None, description="Filter by archived status"),
    folder_id: int | None = Query(None, description="Filter by folder ID"),
):
    """Get chats with metadata, paginated. Returns most recent chats first.

    If 'search' is provided, returns all chats matching the search query (up to limit).
    Search is case-insensitive and matches title, first_name, last_name, or username.

    v6.2.0: Added archived and folder_id filters.
    """
    try:
        # ONE path for every principal. The entitlement rides into SQL as WHERE
        # predicates, so limit/offset/COUNT all describe the same visible row
        # set and a restricted viewer touches only the rows it may see.
        #
        # This used to fork: the restricted branch called get_all_chats() with
        # NO limit, filtered in Python, then sliced. Every chat row in the
        # archive was materialised — each carrying the correlated MAX(date)
        # subquery — to render one page, so /api/chats went from slow to
        # unusable as the archive grew (on a large archive, >120s for a viewer
        # entitled to a single chat).
        #
        # fold_shared is what turns two accounts' copies of one channel into
        # one row carrying both account ids (8.12). It rides into the SAME two
        # calls as the scope, for the same reason: total and has_more have to
        # count the rows the page actually shows.
        #
        # with_preview (9.0) is the second line of each row: the newest message
        # not deleted in Telegram, read from the very copy the row's ref opens,
        # so it shows nothing the principal could not open in the chat. It is
        # text and a media kind only, never a file or a transcript, so a
        # no-download login and a share link see it as they see the chat.
        scope = _chat_scope(user)
        senders = await _sender_source(user)
        chats = await db.get_all_chats(
            limit=limit,
            offset=offset,
            search=search,
            archived=archived,
            folder_id=folder_id,
            scope=scope,
            fold_shared=True,
            with_preview=True,
            senders=senders,
        )
        total = await db.get_chat_count(
            search=search, archived=archived, folder_id=folder_id, scope=scope, fold_shared=True
        )

        # Ref-addressed avatar URLs; the avatar bytes route re-resolves at serve
        # time, this only decides whether the viewer renders an <img> at all.
        avatar_urls = await _chat_avatar_urls(
            [
                (chat.get("account_id"), chat.get("id"), chat.get("type"), chat.get("ref"), chat.get("avatar_photo_id"))
                for chat in chats
            ],
            senders,
        )
        for chat, avatar_url in zip(chats, avatar_urls, strict=True):
            chat["avatar_url"] = avatar_url

        return {
            "chats": chats,
            "total": total,
            "limit": limit,
            "offset": offset,
            "has_more": offset + len(chats) < total,
        }
    except Exception as e:
        logger.error(f"Error fetching chats: {type(e).__name__}")
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")


@app.get("/api/chats/{chat_ref}")
async def get_chat(chat: ChatContext = Depends(require_chat), user: UserContext = Depends(require_auth)):
    """One chat by its opaque ref, shaped like a chat-list row.

    Deep links (push notifications, shared message links, global search hits)
    can point at any entitled chat, not just the page the sidebar has loaded;
    this is how the viewer resolves the rest without paging the whole list.

    The row carries ``accounts`` like a chat-list row does, so a chat opened
    from a deep link shows the same account badges as one opened from the
    sidebar. Nothing is folded here: the ref names one copy and the caller
    asked for that copy.
    """
    try:
        row = await db.get_chat_by_ref(chat.ref, account_id=chat.account_id)
        # Inside the same try as the read it belongs to: both reads answer one
        # response, so both must fail the same way. The 404 below is raised
        # after it for the obvious reason — an HTTPException thrown in here
        # would be caught by this handler and reported as a 500.
        accounts = await _chat_account_ids(row, user) if row else None
    except Exception as e:
        logger.error(f"Error fetching chat: {type(e).__name__}")
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")
    if not row:
        raise HTTPException(status_code=404, detail="Chat not found")
    (row["avatar_url"],) = await _chat_avatar_urls(
        [(row.get("account_id"), row["id"], row.get("type"), row["ref"], row.get("avatar_photo_id"))],
        await _sender_source(user),
    )
    row["accounts"] = accounts
    return row


async def _chat_account_ids(row: dict, user: UserContext) -> list[int]:
    """The entitled accounts holding ``row``'s chat, for one already-resolved row.

    Same answer the chat list attaches, asked one row at a time. A private
    chat answers with its own account without a query — an id shared with
    another account is a different conversation there, never the same one.
    """
    if row.get("type") == PRIVATE_CHAT_TYPE:
        return [row["account_id"]]
    holders = await db.get_chat_account_ids([row["id"]], scope=_chat_scope(user))
    return holders.get(row["id"]) or [row["account_id"]]


# Set on a messages page when the viewer asked to hide pending media and the
# chat holds a message that filter can hide; the viewer shows its notice then.
PENDING_MEDIA_HIDDEN_HEADER = "x-viewer-pending-media-hidden"


@app.get("/api/chats/{chat_ref}/messages")
async def get_messages(
    response: Response,
    chat: ChatContext = Depends(require_chat),
    user: UserContext = Depends(require_auth),
    limit: int = Query(50, ge=1, le=500),
    offset: int = Query(0, ge=0),
    search: str | None = None,
    before_date: str | None = None,
    before_id: int | None = None,
    after_id: int | None = None,
    topic_id: int | None = None,
    deleted_only: bool = False,
    edited_only: bool = False,
    hide_pending_media: bool = False,
    hide_service: bool = False,
):
    """
    Get messages for a specific chat with user and media info.

    Supports two pagination modes:
    - Offset-based: ?offset=100 (slower for large offsets)
    - Cursor-based: ?before_date=2026-01-15T12:00:00&before_id=12345 (O(1) performance)
      A lone ?before_id=N returns rows with id < N (jump-to-message window),
      and ?after_id=N returns rows with id > N (jump-to-message after-context).

    v6.2.0: Added topic_id filter for forum topic messages.

    ``deleted_only=true`` keeps only the messages deleted in Telegram that the
    archive kept (``is_deleted=1``), newest first like every other mode. It
    reads, never writes, and stays inside the chat the route already resolved
    for this viewer, so it cannot widen what a viewer sees. With no ``search``
    it lists every deletion of the chat; with one it narrows the search.

    ``edited_only=true`` does the same for edits: the messages Telegram marks
    as edited (``edit_date`` set and ``edit_hide`` not) or with at least one
    earlier version kept in ``message_versions``. The same read-only narrowing, inside the same chat.

    ``hide_pending_media=true`` and ``hide_service=true`` are the viewer's two
    opt-in display filters, both off by default. The first drops the messages
    whose media the backup will still try to download (under
    ``MEDIA_MAX_DOWNLOAD_ATTEMPTS``), the second the service messages. They
    apply to every pagination mode and to the search count alike; the viewer
    leaves them off for an explicit jump to a message. With
    ``hide_pending_media`` on, the response carries
    ``x-viewer-pending-media-hidden: 1`` when the chat holds such a message.

    Cursor-based pagination is preferred for infinite scroll.
    """
    # Parse before_date if provided
    parsed_before_date = None
    if before_date:
        try:
            parsed_before_date = datetime.fromisoformat(before_date.replace("Z", "+00:00"))
            # Message.date is naive UTC — convert the instant, never just relabel it
            if parsed_before_date.tzinfo:
                parsed_before_date = parsed_before_date.astimezone(UTC).replace(tzinfo=None)
        except ValueError:
            raise HTTPException(status_code=400, detail="Invalid before_date format. Use ISO 8601.")

    try:
        senders = await _sender_source(user)
        messages = await db.get_messages_paginated(
            chat_id=chat.chat_id,
            limit=limit,
            offset=offset,
            search=search,
            before_date=parsed_before_date,
            before_id=before_id,
            after_id=after_id,
            topic_id=topic_id,
            account_id=chat.account_id,
            with_transcripts=not user.no_download,
            deleted_only=deleted_only,
            edited_only=edited_only,
            hide_pending_media=hide_pending_media,
            hide_service=hide_service,
            pending_media_max_attempts=config.max_media_download_attempts,
            senders=senders,
        )
        if hide_pending_media and await db.chat_has_actionable_pending_media(
            chat.chat_id, account_id=chat.account_id, max_attempts=config.max_media_download_attempts
        ):
            response.headers[PENDING_MEDIA_HIDDEN_HEADER] = "1"
        # get_messages_paginated returns a list of message dicts; guard so an
        # unexpected shape can never turn a read into a 500.
        if isinstance(messages, list):
            await _attach_transcripts(messages, chat)
            _attach_message_payload_urls(messages, chat, await _sender_photos(messages, chat, senders))
            await _mask_unentitled_sender_accounts(messages, user)
        if user.no_download:
            _strip_original_media_paths(messages)
        return messages
    except Exception as e:
        logger.error(f"Error fetching messages: {type(e).__name__}")
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")


@app.get("/api/chats/{chat_ref}/messages/search-count")
async def count_chat_messages(
    q: str | None = Query(None, max_length=500),
    topic_id: int | None = None,
    deleted_only: bool = False,
    edited_only: bool = False,
    hide_pending_media: bool = False,
    hide_service: bool = False,
    chat: ChatContext = Depends(require_chat),
    user: UserContext = Depends(require_auth),
):
    """The size of the chat-search result set, for the "1 of N" navigator.

    Uses exactly the filters the messages page uses, including the forum topic,
    the viewer's two display filters and a no-download login's text-only
    search. Read-only and inside the chat the route already resolved (``require_chat`` needs the database, so the
    body never runs without one).
    """
    try:
        count = await db.count_messages_for_search(
            chat.chat_id,
            search=(q or "").strip() or None,
            topic_id=topic_id,
            account_id=chat.account_id,
            with_transcripts=not user.no_download,
            deleted_only=deleted_only,
            edited_only=edited_only,
            hide_pending_media=hide_pending_media,
            hide_service=hide_service,
            pending_media_max_attempts=config.max_media_download_attempts,
        )
    except Exception as e:
        logger.error(f"Error counting chat search: {type(e).__name__}")
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")
    return {"count": count}


# A tag is a #hashtag (word chars, at least one non-digit — Telegram excludes
# pure numbers) or a $CASHTAG (1-8 latin letters, the official shape).
_TAG_PATTERN = re.compile(r"^#(?!\d+$)\w{1,64}$|^\$[A-Z]{1,8}$")


@app.get("/api/tags/{tag}")
async def search_tag(
    tag: str,
    user: UserContext = Depends(require_auth),
    scope: str = Query("all", pattern="^(chat|mine|all)$"),
    chat_ref: str | None = None,
    limit: int = Query(50, ge=1, le=200),
    offset: int = Query(0, ge=0),
    hide_pending_media: bool = False,
    hide_service: bool = False,
):
    """Messages using a #hashtag or $cashtag, newest first — the tag view.

    Mirrors the official clients' tag tabs mapped onto an archive:
    ``scope=chat`` is This Chat (requires ``chat_ref``, entitlement-enforced by
    the same resolver as every chat route), ``scope=mine`` is My Messages (the
    archive's outgoing side), ``scope=all`` is the whole entitled archive.
    Restricted viewers are filtered in SQL via the same ChatScope as the chat
    list, so this route can never widen what a viewer sees.
    """
    if not _TAG_PATTERN.match(tag):
        raise HTTPException(status_code=400, detail="Not a recognizable #hashtag or $cashtag")
    kwargs: dict[str, Any] = {
        "scope": _chat_scope(user),
        "limit": limit,
        "offset": offset,
        "fold_shared": True,
    }
    if scope == "chat":
        if not chat_ref:
            raise HTTPException(status_code=400, detail="scope=chat requires chat_ref")
        chat = await _resolve_chat_ref(chat_ref, user)
        kwargs.update(chat_id=chat.chat_id, account_id=chat.account_id)
        if hide_pending_media or hide_service:
            kwargs.update(
                hide_pending_media=hide_pending_media,
                hide_service=hide_service,
                pending_media_max_attempts=config.max_media_download_attempts,
            )
    elif scope == "mine":
        kwargs["outgoing_only"] = True
    try:
        payload = await db.search_messages_by_tag(tag, **kwargs)
    except Exception as e:
        # Type name only: SQLAlchemy exception text can echo statement
        # parameters — the tag and the viewer's scope ids.
        logger.error(f"Error searching tag: {type(e).__name__}")
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")
    # One response shape for every adapter: the navigator's total is the
    # matched set's size, not the loaded page's, even if a source omits it.
    payload.setdefault("total", len(payload.get("results") or []))
    payload.setdefault("total_capped", False)
    payload["tag"] = tag
    await _mask_unentitled_sender_accounts(payload.get("results") or [], user)
    return payload


def _parse_changes_bound(value: str, param: str) -> datetime:
    """ISO bound to naive UTC — the #365 conversion contract (convert, never relabel)."""
    try:
        parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
    except ValueError:
        raise HTTPException(status_code=400, detail=f"Invalid {param} date. Use ISO 8601.") from None
    if parsed.tzinfo:
        parsed = parsed.astimezone(UTC).replace(tzinfo=None)
    return parsed


@app.get("/api/changes")
async def get_recent_changes(
    user: UserContext = Depends(require_auth),
    since: str | None = Query(None),
    before: str | None = Query(None),
    cursor: str | None = Query(None),
    limit: int = Query(50, ge=1, le=200),
    chat_ref: str | None = Query(None),
    reactions: bool = Query(False),
):
    """What changed: deletions, edits, transcripts and reactions taken back, newest first.

    ``since`` bounds the window's start (inclusive). ``cursor`` pages older:
    pass the response's ``next_cursor`` back and the next page starts right
    after the last row, so a walk lists every row once. ``before`` is the
    older date-only bound (``next_before`` is still sent for it), which skips
    rows sharing the date it names. Entitlements are the
    chat list's own compiled scope, so a restricted viewer sees only their
    chats' changes.

    ``chat_ref`` narrows the feed to that one chat. It resolves through the
    same resolver as every {chat_ref} route, so a chat the viewer may not see
    answers exactly like an unknown one: 404.

    ``reactions=true`` adds the reactions taken back (``kind`` "reaction"),
    under the same scope. They are left out unless asked for, since they
    come and go far more often than the rest.
    """
    parsed_since = _parse_changes_bound(since, "since") if since else None
    parsed_before = _parse_changes_bound(before, "before") if before else None
    if cursor is not None:
        try:
            await db.decode_changes_cursor(cursor)
        except ValueError:
            raise HTTPException(status_code=400, detail="Invalid cursor. Pass next_cursor back as it came.") from None
    chat = await _resolve_chat_ref(chat_ref, user) if chat_ref is not None else None
    try:
        changes = await db.get_recent_changes(
            since=parsed_since,
            before=parsed_before,
            cursor=cursor,
            limit=limit,
            scope=_chat_scope(user),
            with_transcripts=not user.no_download,
            with_reactions=reactions,
            chat_id=chat.chat_id if chat else None,
            account_id=chat.account_id if chat else None,
        )
        full_page = len(changes) == limit
        return JSONResponse(
            {
                "changes": changes,
                "next_cursor": changes[-1]["cursor"] if full_page else None,
                "next_before": changes[-1]["date"] if full_page else None,
            },
            headers={"Cache-Control": "private, no-store"},
        )
    except HTTPException:
        raise
    except Exception as e:
        # Counts/types only — feed rows carry chat titles and message text.
        logger.error(f"Error building the changes feed: {type(e).__name__}")
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")


@app.get("/api/chats/{chat_ref}/messages/{message_id}/versions")
async def get_message_versions(
    message_id: int,
    chat: ChatContext = Depends(require_chat),
    user: UserContext = Depends(require_auth),
    limit: int = Query(100, ge=1, le=500),
):
    """Get preserved previous versions for a message.

    A version whose photo or file an edit replaced carries it as ``media``.
    Each gets a ref-addressed ``url`` when its file was downloaded; the stored
    path never leaves the server, and a no-download login gets no URL.
    """
    try:
        versions = await db.get_message_versions(
            chat_id=chat.chat_id, message_id=message_id, limit=limit, account_id=chat.account_id
        )
        for version in versions:
            if "entities" in version:
                version["entities"] = _string_document_ids(version["entities"])
            for media in version.get("media") or ():
                has_file = bool(media.pop("file_path", None)) and bool(media.get("downloaded"))
                media.pop("id", None)
                media_key = _media_version_key(message_id, media.pop("number", None))
                if user.no_download:
                    media["url"] = None
                    media["downloaded"] = False
                    media["no_download"] = True
                elif has_file and media_key:
                    media["url"] = f"/media/{chat.ref}/{_encode_media_key(media_key)}"
                else:
                    media["url"] = None
        return versions
    except Exception as e:
        logger.error(f"Error fetching message versions: {type(e).__name__}")
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")


@app.get("/api/chats/{chat_ref}/avatars")
async def get_chat_avatar_history(chat: ChatContext = Depends(require_chat)):
    """Every profile photo this chat's account saw for it, newest first.

    ``photo_id`` None is a sighting of the photo being removed and has no URL.
    ``available`` says whether that photo's file is on disk. No chat ids.
    """
    try:
        history = await db.get_avatar_history(chat.chat_id, account_id=chat.account_id)
    except Exception as e:
        logger.error(f"Error fetching avatar history: {type(e).__name__}")
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")
    entries = []
    for row in history:
        photo_id = row["photo_id"]
        path = _exact_avatar_path(chat.chat_id, chat.type or "private", photo_id) if photo_id is not None else None
        entries.append(
            {
                "photo_id": photo_id,
                "seen_at": row["seen_at"].isoformat(),
                "url": f"/media/avatar/{chat.ref}?photo_id={photo_id}" if photo_id is not None else None,
                "available": path is not None,
            }
        )
    return entries


def _transcript_payload(row: dict) -> dict:
    """One transcript row for the API: datetimes as ISO strings, nothing dropped."""
    payload = dict(row)
    for key in ("requested_at", "completed_at", "created_at", "job_stored_at"):
        value = payload.get(key)
        payload[key] = value.isoformat() if isinstance(value, datetime) else value
    return payload


@app.get("/api/media/{media_id}/transcripts")
async def get_media_transcripts(media_id: str, user: UserContext = Depends(require_auth)):
    """Every transcript row for one media, newest first (docs/TRANSCRIPTION.md).

    For a client that holds the storage id; the browser uses the chat route
    below instead. A media id names one row per account, so each
    account's copy is resolved to its chat and passes the same visibility
    rule as every ``{chat_ref}`` route; an id that names nothing the caller
    may see is a uniform 404.
    """
    if not db:
        raise HTTPException(status_code=503, detail="Database not available")
    if user.no_download:
        raise HTTPException(status_code=403, detail="Downloads disabled for this account")
    try:
        rows: list[dict] = []
        visible = False
        for pair in await db.get_media_chat_pairs(media_id):
            chat = await db.get_chat_by_id(pair["chat_id"], account_id=pair["account_id"])
            if not chat or not chat.get("ref") or not _chat_visible(user, chat):
                continue
            visible = True
            rows.extend(await db.list_media_transcripts(media_id, account_id=pair["account_id"]))
    except Exception as e:
        logger.error(f"Error fetching transcripts: {type(e).__name__}")
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")
    if not visible:
        raise HTTPException(status_code=404, detail="Media not found")
    rows.sort(key=lambda row: row["id"], reverse=True)
    return [_transcript_payload(row) for row in rows]


def _transcription_on() -> bool:
    return getattr(config, "transcription_enabled", False) is True


# The columns a bubble renders. The hashes, the job id and the storage media
# id stay out: the last spells the chat id. Words and segments stay out of the
# page payload too; they can run to thousands of entries per transcript.
_TRANSCRIPT_VIEW_FIELDS = (
    "id",
    "status",
    "error",
    "text",
    "language",
    "source",
    "engine_name",
    "engine_version",
    "preset",
    "models",
    "confidence",
    "duration_s",
    "requested_at",
    "completed_at",
)


def _speaker_turns(segments: Any) -> list[dict] | None:
    """The text as speaker turns when the segments name more than one real speaker, else None.

    Speakers are numbered 1, 2, ... in the order they first speak, and a
    run of segments by one speaker is one turn. A segment whose label names
    nobody (no label, akou's ``s?``, ``unknown``) joins the turn before it,
    or the first turn when it comes first; only real labels count toward
    "more than one speaker". The text stays plain; the bubble escapes it.
    """
    if not isinstance(segments, list):
        return None
    numbers: dict[str, int] = {}
    turns: list[dict] = []
    leading: list[str] = []
    for segment in segments:
        text = segment.get("text") if isinstance(segment, dict) else None
        if not isinstance(text, str) or not text.strip():
            continue
        speaker = real_speaker_label(segment.get("speaker"))
        if speaker is None:
            if turns:
                turns[-1]["text"] += " " + text.strip()
            else:
                leading.append(text.strip())
            continue
        number = numbers.setdefault(speaker, len(numbers) + 1)
        if turns and turns[-1]["speaker"] == number:
            turns[-1]["text"] += " " + text.strip()
        else:
            turns.append({"speaker": number, "text": " ".join([*leading, text.strip()])})
            leading = []
    return turns if len(numbers) > 1 else None


def _transcript_view(row: dict) -> dict:
    """One transcript row as a bubble needs it, datetimes as ISO strings, plus its speaker turns."""
    view = {}
    for key in _TRANSCRIPT_VIEW_FIELDS:
        value = row.get(key)
        view[key] = value.isoformat() if isinstance(value, datetime) else value
    view["turns"] = _speaker_turns(row.get("segments"))
    return view


def _set_media_transcripts(media: dict, rows: list[dict]) -> None:
    """``media.transcripts``: every row newest first; ``media.transcript``: the newest done one."""
    views = [_transcript_view(row) for row in rows]
    media["transcripts"] = views
    media["transcript"] = next((view for view in views if view["status"] == "done"), None)


async def _attach_transcripts(messages: list, chat: ChatContext) -> None:
    """Put each page's transcript rows on its media, in one query.

    Runs before ``_attach_message_payload_urls``, which rewrites ``media.id``
    from the storage id this lookup needs. A failure costs the bubbles their
    transcripts, never the page.
    """
    await _attach_media_transcripts(
        [
            message["media"]
            for message in messages
            if isinstance(message, dict) and isinstance(message.get("media"), dict)
        ],
        chat,
    )


async def _attach_media_transcripts(media_dicts: list, chat: ChatContext) -> None:
    """``media.transcript`` and ``media.transcripts`` on media dicts that still carry their storage id."""
    if not _transcription_on() or not db:
        return
    pages = [media for media in media_dicts if isinstance(media, dict) and media.get("id")]
    if not pages:
        return
    try:
        by_media = await db.list_transcripts_for_media_ids(
            [media["id"] for media in pages], account_id=chat.account_id, with_twins=True
        )
    except Exception as e:
        logger.debug(f"Transcripts not attached: {type(e).__name__}")
        return
    if not isinstance(by_media, dict):
        return
    for media in pages:
        rows = by_media.get(media["id"]) or []
        # A media with sound carries the transcript button even with no row yet.
        if rows or is_transcribable(media.get("type"), media.get("mime_type")):
            _set_media_transcripts(media, rows)


@app.get("/api/transcription/status")
async def get_transcription_status(user: UserContext = Depends(require_auth)):
    """What the bubble and the settings row need to know, and nothing more.

    ``configured`` says a server URL is set; the URL itself is not returned.
    The server name and version come from the ``app_settings`` row the backup
    writes when it detects the server; the viewer never asks the server.
    """
    enabled = _transcription_on()
    configured = enabled and bool(getattr(config, "transcription_url", ""))
    server = None
    if configured and db:
        try:
            server = await db.get_transcription_server()
        except Exception as e:
            logger.debug(f"Transcription server row unreadable: {type(e).__name__}")
    return {
        "enabled": enabled,
        "configured": configured,
        "server_name": (server or {}).get("name") or None,
        "server_version": (server or {}).get("version") or None,
    }


def _transcript_ask_client(request: Request, user: UserContext, auth_cookie: str | None) -> str:
    """The key a transcript press counts against: the session, else the proxy user, else the address.

    With ALLOW_ANONYMOUS_VIEWER every caller is the same "anonymous", so the
    client address is the key, found the way the login rate limit finds it
    (proxy headers only with TRUST_PROXY_HEADERS). A cookie that is not this
    principal's session (proxy auth won over a stale cookie) is ignored.
    """
    if not AUTH_ENABLED and not _PROXY_AUTH_ENABLED:
        return f"ip:{_get_client_ip(request)}"
    session = _sessions.get(auth_cookie) if auth_cookie else None
    if session is not None and session.username == user.username:
        return f"session:{auth_cookie}"
    return f"user:{user.username}"


def _transcript_ask_wait(client: str) -> int:
    """Seconds before ``client`` may press again, or 0 and the press is recorded.

    TRANSCRIPTION_ASK_RATE_LIMIT presses per ``_TRANSCRIPT_ASK_WINDOW``
    seconds; 0 is no limit. The check and the record run with no await
    between them, so presses sent at once cannot all pass the same count.
    """
    limit = getattr(config, "transcription_ask_rate_limit", 0)
    if not isinstance(limit, int) or limit <= 0:
        return 0
    now = time.time()
    presses = [t for t in _transcript_asks.get(client, []) if now - t < _TRANSCRIPT_ASK_WINDOW]
    if len(presses) >= limit:
        _transcript_asks[client] = presses
        return max(1, math.ceil(_TRANSCRIPT_ASK_WINDOW - (now - presses[0])))
    presses.append(now)
    _transcript_asks[client] = presses
    return 0


def _forget_transcript_ask(client: str) -> None:
    """Take back the press ``_transcript_ask_wait`` just recorded, for a press the cap refused."""
    presses = _transcript_asks.get(client)
    if presses:
        presses.pop()


def _sweep_transcript_asks(now: float) -> None:
    """Drop the clients whose presses are all older than the window, so the dict stays bounded."""
    stale = [key for key, ts in _transcript_asks.items() if all(now - t >= _TRANSCRIPT_ASK_WINDOW for t in ts)]
    for key in stale:
        _transcript_asks.pop(key, None)


def _too_many_asks(detail: str, retry_after: int) -> HTTPException:
    return HTTPException(status_code=429, detail=detail, headers={"Retry-After": str(retry_after)})


async def _ask_transcript(media: dict | None, account_id: int, user: UserContext, client: str) -> dict:
    """The insert-only ask-now: a ``queued`` row with ``job_id`` NULL, or the open one.

    ``force`` because a login's click may add a row after a done one, which
    the drain never does. An open viewer (ALLOW_ANONYMOUS_VIEWER) gets no
    ``force``: a press on a file whose newest row is ``done`` or ``skipped``
    returns that row and writes nothing, so an anonymous caller cannot send a
    finished file to the transcription server again. No preset: the viewer does not read it, and a queued
    row without one is what the drain query sends first. No outbound request.
    A media the drain would never send is a 409 and no row: one with no
    sound (``is_transcribable``, whatever TRANSCRIPTION_TYPES says, since the
    drain query lets an ask-now row through the type filter), or a file not
    downloaded yet, whose queued row would never move.

    Two limits answer 429 with Retry-After, for everyone but the master, who
    can change every setting anyway: TRANSCRIPTION_ASK_RATE_LIMIT presses per
    client, and TRANSCRIPTION_ASK_MAX_OPEN ask-now rows waiting for the
    backup across the archive. A press that writes nothing (an open newest
    row, or a finished one in an open viewer) returns that row before either
    limit and costs no press; a press the cap refuses costs none either.
    """
    if not media or not is_transcribable(media.get("type"), media.get("mime_type")):
        raise HTTPException(status_code=409, detail="Only voice, audio and video can be transcribed")
    if not media.get("downloaded"):
        raise HTTPException(status_code=409, detail="Not downloaded yet")
    anonymous = not AUTH_ENABLED and not _PROXY_AUTH_ENABLED
    newest = await db.get_newest_media_transcript(media["id"], account_id=account_id)
    if newest is not None and newest["status"] in TRANSCRIPT_OPEN_STATUSES:
        return newest
    if anonymous and newest is not None and newest["status"] in ("done", "skipped"):
        return newest
    force = not anonymous
    wait = 0 if user.role == "master" else _transcript_ask_wait(client)
    if wait:
        minutes = math.ceil(wait / 60)
        unit = "minute" if minutes == 1 else "minutes"
        raise _too_many_asks(f"Too many transcript requests. Try again in {minutes} {unit}.", wait)
    cap = getattr(config, "transcription_ask_max_open", 0)
    if user.role == "master" or not isinstance(cap, int) or cap <= 0:
        row = await db.enqueue_media_transcript(media["id"], account_id=account_id, force=force)
    else:
        async with _transcript_ask_lock:
            since = utcnow_naive() - _TRANSCRIPT_ASK_WAIT_WINDOW
            if await db.count_waiting_transcript_asks(since=since) >= cap:
                _forget_transcript_ask(client)
                raise _too_many_asks(
                    "Many transcripts are waiting to be sent. Try again later.",
                    _TRANSCRIPT_ASK_FULL_RETRY_SECONDS,
                )
            row = await db.enqueue_media_transcript(media["id"], account_id=account_id, force=force)
    if row is None:
        # Only when a racing insert won and its row vanished before the re-read,
        # or, without ``force``, the file finished since the read above.
        raise HTTPException(status_code=503, detail="Try again")
    return row


def _raise_for_transcript_error(e: Exception, action: str) -> None:
    logger.error(f"Error {action} transcripts: {type(e).__name__}")
    if _is_db_connection_error(e):
        raise HTTPException(status_code=503, detail="Database temporarily unavailable")
    raise HTTPException(status_code=500, detail="Internal server error")


@app.post("/api/media/{media_id}/transcripts")
async def ask_media_transcript(
    media_id: str,
    request: Request,
    user: UserContext = Depends(require_auth),
    auth_cookie: str | None = Cookie(default=None, alias=AUTH_COOKIE_NAME),
):
    """Ask for a transcript now: insert-only, same scoping as the GET beside it.

    Inserts a ``queued`` row with ``job_id`` NULL unless the newest row is
    already open, in which case that row comes back and nothing is written.
    The next drain in the backup sends it first. The viewer makes no request
    to the transcription server. An id the caller may not see is a 404, and
    a press past the ask limits is a 429 (``_ask_transcript``).
    """
    if not db:
        raise HTTPException(status_code=503, detail="Database not available")
    if user.no_download:
        raise HTTPException(status_code=403, detail="Downloads disabled for this account")
    if not _transcription_on():
        raise HTTPException(status_code=409, detail="Transcription is off")
    try:
        account_id = None
        for pair in await db.get_media_chat_pairs(media_id):
            chat = await db.get_chat_by_id(pair["chat_id"], account_id=pair["account_id"])
            if chat and chat.get("ref") and _chat_visible(user, chat):
                account_id = pair["account_id"]
                break
        if account_id is None:
            raise HTTPException(status_code=404, detail="Media not found")
        media = await db.get_media_by_id(media_id, account_id=account_id)
        row = await _ask_transcript(media, account_id, user, _transcript_ask_client(request, user, auth_cookie))
    except HTTPException:
        raise
    except Exception as e:
        _raise_for_transcript_error(e, "asking for")
    return _transcript_payload(row)


@app.get("/api/chats/{chat_ref}/media/{media_key}/transcripts")
async def get_chat_media_transcripts(
    media_key: str, chat: ChatContext = Depends(require_chat), user: UserContext = Depends(require_auth)
):
    """The bubble's rows, addressed by chat ref + ``{message_id}_{type}``, newest first.

    What the browser fetches on a realtime ``transcript`` frame: it never
    holds a storage media id, which spells the chat id.
    """
    if user.no_download:
        raise HTTPException(status_code=403, detail="Downloads disabled for this account")
    media = await _entitled_media_row(chat, media_key)
    try:
        by_media = await db.list_transcripts_for_media_ids([media["id"]], account_id=chat.account_id, with_twins=True)
    except Exception as e:
        _raise_for_transcript_error(e, "fetching")
    return [_transcript_view(row) for row in by_media.get(media["id"], [])]


@app.post("/api/chats/{chat_ref}/media/{media_key}/transcripts")
async def ask_chat_media_transcript(
    media_key: str,
    request: Request,
    chat: ChatContext = Depends(require_chat),
    user: UserContext = Depends(require_auth),
    auth_cookie: str | None = Cookie(default=None, alias=AUTH_COOKIE_NAME),
):
    """The bubble's ask-now, the same insert-only rule as ``POST /api/media/{media_id}/transcripts``."""
    if user.no_download:
        raise HTTPException(status_code=403, detail="Downloads disabled for this account")
    if not _transcription_on():
        raise HTTPException(status_code=409, detail="Transcription is off")
    # An earlier media is read-only history: no transcript is asked for it.
    media = await _entitled_media_row(chat, media_key, earlier_media=False)
    try:
        row = await _ask_transcript(media, chat.account_id, user, _transcript_ask_client(request, user, auth_cookie))
    except HTTPException:
        raise
    except Exception as e:
        _raise_for_transcript_error(e, "asking for")
    return _transcript_view(row)


@app.get("/api/chats/{chat_ref}/pinned")
async def get_pinned_messages(chat: ChatContext = Depends(require_chat), user: UserContext = Depends(require_auth)):
    """Get all pinned messages for a chat, ordered by date descending (newest first)."""
    try:
        senders = await _sender_source(user)
        pinned_messages = await db.get_pinned_messages(chat.chat_id, account_id=chat.account_id, senders=senders)
        # Same renderer as the message list, so the same ref-addressed URLs.
        if isinstance(pinned_messages, list):
            await _attach_transcripts(pinned_messages, chat)
            _attach_message_payload_urls(pinned_messages, chat, await _sender_photos(pinned_messages, chat, senders))
            await _mask_unentitled_sender_accounts(pinned_messages, user)
        if user.no_download:
            _strip_original_media_paths(pinned_messages)
        return pinned_messages  # Returns empty list if no pinned messages
    except Exception as e:
        logger.error(f"Error fetching pinned messages: {type(e).__name__}")
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")


@app.get("/api/chats/{chat_ref}/media")
async def get_chat_media(
    types: str = Query(default=""),
    limit: int = Query(default=50, ge=1, le=200),
    before_id: str = Query(default=""),
    after_id: str = Query(default=""),
    chat: ChatContext = Depends(require_chat),
    user: UserContext = Depends(require_auth),
):
    """Get paginated media items for a chat, with optional type filtering.

    ``before_id`` pages BACKWARD (older) and ``after_id`` pages FORWARD (newer);
    both are the CHAT-FREE ``{message_id}_{type}`` key this endpoint returns as
    each item's ``id`` — the chat id no longer rides in the query string. They
    are mutually exclusive — asking for a page both before X and after Y has no
    meaning here, so it is rejected instead of silently honouring one. An
    unresolvable or foreign token yields an empty page in either direction (#266).
    """
    if not db:
        raise HTTPException(status_code=503, detail="Database not available")

    if before_id and after_id:
        raise HTTPException(status_code=400, detail="before_id and after_id are mutually exclusive")

    media_types = [t.strip() for t in types.split(",") if t.strip()] or None

    # The URL token is the chat-free ``{message_id}_{type}`` key; the adapter
    # resolves it against the row's own columns. It used to be turned back into
    # a storage id by prepending the chat, which no imported row carries, so
    # paging past the first imported item resolved no cursor and the gallery
    # dead-ended (#423).
    #
    # A token that resolves to no row yields an empty page, and so must one that
    # does not even parse. Handing the adapter None for a cursor the caller DID
    # supply would mean "no cursor at all" and serve the first page again,
    # restarting pagination instead of ending it (#266 semantics).
    before_key = _parse_media_key(before_id) if before_id else None
    after_key = _parse_media_key(after_id) if after_id else None
    if (before_id and before_key is None) or (after_id and after_key is None):
        return {"items": [], "has_more": False}

    try:
        result = await db.get_media_paginated(
            chat.chat_id,
            media_types=media_types,
            limit=limit,
            before_key=before_key,
            after_key=after_key,
            account_id=chat.account_id,
            senders=await _sender_source(user),
        )
        # Before the id below becomes the chat-free key: the lookup needs the storage id.
        # A no-download login does not read what the audio says either.
        if not user.no_download:
            await _attach_media_transcripts(result["items"], chat)
        for item in result["items"]:
            media_key = _url_media_key(item.get("message_id"), item.get("type"))
            storage_id = item.get("id")
            item["id"] = media_key

            relative = _media_relative_path(item.get("file_path", "") or "")
            if relative is None or media_key is None:
                item["thumb_url"] = None
                item.pop("file_path", None)
                continue

            filename = relative.rsplit("/", 1)[-1]
            ext = filename.rsplit(".", 1)[-1].lower() if "." in filename else ""
            if ext in THUMBNAIL_EXTENSIONS:
                item["thumb_url"] = _current_media_url(chat.ref, media_key, storage_id, "/media/thumb/320/")
            else:
                item["thumb_url"] = None

            if user.no_download:
                item.pop("file_path", None)
                # serve_thumbnail refuses derived bytes for these accounts, so a
                # thumb_url here would only render as a broken image; dropping it
                # lights up the gallery's own placeholder instead.
                item["thumb_url"] = None
            else:
                item["media_url"] = _current_media_url(chat.ref, media_key, storage_id)

        return result
    except Exception as e:
        logger.error(f"Error fetching chat media: {type(e).__name__}")
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")


@app.get("/api/chats/{chat_ref}/media/counts")
async def get_chat_media_counts(chat: ChatContext = Depends(require_chat)):
    """Get media type counts for a chat."""
    if not db:
        raise HTTPException(status_code=503, detail="Database not available")

    try:
        counts = await db.get_media_counts(chat.chat_id, account_id=chat.account_id)
        return counts
    except Exception as e:
        logger.error(f"Error fetching media counts: {type(e).__name__}")
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")


@app.get("/api/folders")
async def get_folders(user: UserContext = Depends(require_auth)):
    """Get all chat folders with their chat counts.

    v6.2.0: Returns user-created Telegram folders (dialog filters).
    """
    try:
        visible_chat_pairs = await _visible_chat_pair_set(user)
        folders = await db.get_all_folders(allowed_chat_pairs=visible_chat_pairs)
        return {"folders": folders}
    except Exception as e:
        logger.error(f"Error fetching folders: {type(e).__name__}")
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")


@app.get("/api/chats/{chat_ref}/topics")
async def get_chat_topics(chat: ChatContext = Depends(require_chat)):
    """Get forum topics for a chat.

    v6.2.0: Returns topic list with message counts for forum-enabled chats.
    """
    try:
        topics = await db.get_forum_topics(chat.chat_id, account_id=chat.account_id)
        return {"topics": topics}
    except Exception as e:
        logger.error(f"Error fetching topics: {type(e).__name__}")
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")


@app.get("/api/archived/count")
async def get_archived_count(user: UserContext = Depends(require_auth)):
    """Get the number of archived chats.

    v6.2.0: Used by the viewer to display the archived section badge.
    Respects DISPLAY_CHAT_IDS so restricted viewers only see relevant archived chats.

    ONE path for every principal, counted through the same call the archived
    chat list pages with. The unrestricted branch used to take a plain
    COUNT(*) shortcut, which was equivalent until 8.12 gave the list a folding
    rule: a master would then have been told it had more archived chats than
    the list could ever show it.
    """
    try:
        count = await db.get_chat_count(archived=True, scope=_chat_scope(user), fold_shared=True)
        return {"count": count}
    except Exception as e:
        logger.error(f"Error fetching archived count: {type(e).__name__}")
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")


@app.get("/api/stats")
async def get_stats(user: UserContext = Depends(require_auth)):
    """Get cached backup statistics (fast, calculated daily)."""
    try:
        stats = await db.get_cached_statistics()

        # The per-chat map is scoping input, never output: it is keyed by chat
        # id, and a chat id is the one identifier this viewer keeps out of the
        # browser. Nothing in the UI reads it. Both the current key and the
        # pre-8.12.2 one go, so an unrefreshed blob cannot leak it either.
        per_chat = stats.pop(PER_ACCOUNT_CHAT_COUNTS_KEY, None)
        per_chat_media_counts = stats.pop(PER_ACCOUNT_CHAT_MEDIA_COUNTS_KEY, None)
        per_chat_media_bytes = stats.pop(PER_ACCOUNT_CHAT_MEDIA_BYTES_KEY, None)
        stats.pop(LEGACY_CHAT_COUNTS_KEY, None)

        user_chat_pairs = await _visible_chat_pair_set(user)
        if user_chat_pairs is not None:
            # ACL-driven, never data-driven. The totals a restricted principal
            # reads are recomputed from its OWN chats: the archive-wide ones
            # count rows across every account, which is exactly what this
            # block exists to hide.
            visible = _scoped_chat_counts(per_chat, user_chat_pairs)
            stats["chats"] = len(visible)
            stats["messages"] = sum(visible.values())
            # Media figures come from the same per-chat breakdown. A blob
            # calculated before it existed has none, so the archive-wide
            # figures are dropped instead and the UI hides those rows until
            # the next calculation.
            if isinstance(per_chat_media_counts, dict) and isinstance(per_chat_media_bytes, dict):
                stats["media_files"] = sum(_scoped_chat_counts(per_chat_media_counts, user_chat_pairs).values())
                # Bytes are the viewer's own distinct files, not the per-chat
                # sum: a file reposted across chats is stored once, and the
                # cached per-chat figures count it once per chat.
                visible_bytes = await _visible_media_bytes(user_chat_pairs)
                visible_mb = float(round(visible_bytes / (1024 * 1024), 2))
                # Declared sizes can run past real disk use (a missing or
                # truncated file): never show more than the archive-wide figure.
                archive_mb = stats.get("total_size_mb")
                if isinstance(archive_mb, (int, float)) and not isinstance(archive_mb, bool):
                    visible_mb = min(visible_mb, float(archive_mb))
                stats["total_size_mb"] = visible_mb
            else:
                stats.pop("media_files", None)
                stats.pop("total_size_mb", None)

        stats["timezone"] = config.viewer_timezone
        stats["stats_calculation_hour"] = config.stats_calculation_hour
        stats["show_stats"] = config.show_stats  # Whether to show stats UI

        # Is a real-time listener running (written by the backup container)?
        # Per-account keys since 8.1 (#313): active = any account's listener is
        # up; "since" = the earliest active one. The rule is status.py's
        # listener_states, the one Archive status and `telegram-archive status`
        # use: a start time and a fresh heartbeat.
        active_times = [state["active_since"] for state in await listener_states(db) if state["active"]]
        stats["listener_active"] = bool(active_times)
        stats["listener_active_since"] = min(active_times) if active_times else None

        # Check if a backup is currently in progress (written by backup engine)
        backup_in_progress = await db.get_metadata("backup_in_progress")
        stats["backup_in_progress"] = backup_in_progress == "1"

        # Notifications config
        stats["push_notifications"] = config.push_notifications  # off, basic, full
        stats["push_enabled"] = push_manager is not None and push_manager.is_enabled

        # Notifications enabled if ENABLE_NOTIFICATIONS=true OR PUSH_NOTIFICATIONS is basic/full
        stats["enable_notifications"] = config.enable_notifications or config.push_notifications in ("basic", "full")

        return stats
    except Exception as e:
        logger.error(f"Error fetching stats: {type(e).__name__}")
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")


@app.get("/api/status")
async def get_operator_status(user: UserContext = Depends(require_master)):
    """One page's worth of "is my archive healthy right now" (master-only).

    Aggregates signals the system already writes: last backup run and
    in-progress flag, per-account listener liveness, the media pipeline's
    pending/exhausted split, stats freshness and database size. Counts and
    timestamps only — never ids, titles or content. ``telegram-archive status``
    reads the same payload from ``collect_status``.
    """
    try:
        payload = await collect_status(db, config)
        return JSONResponse(payload, headers={"Cache-Control": "private, no-store"})
    except Exception as e:
        logger.error(f"Error building operator status: {type(e).__name__}")
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")


@app.post("/api/stats/refresh")
async def refresh_stats(user: UserContext = Depends(require_master)):
    """Manually trigger stats recalculation (expensive, use sparingly)."""
    try:
        stats = await db.calculate_and_store_statistics(storage_path=config.backup_path)
        # Same rule as the read path: the per-chat maps are scoping input, and
        # their keys are chat ids.
        stats.pop(PER_ACCOUNT_CHAT_COUNTS_KEY, None)
        stats.pop(PER_ACCOUNT_CHAT_MEDIA_COUNTS_KEY, None)
        stats.pop(PER_ACCOUNT_CHAT_MEDIA_BYTES_KEY, None)
        stats["timezone"] = config.viewer_timezone
        return stats
    except Exception as e:
        logger.error(f"Error calculating stats: {type(e).__name__}")
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")


# ============================================================================
# Web Push Notification Endpoints
# ============================================================================


@app.get("/api/push/config")
async def get_push_config():
    """
    Get push notification configuration.

    Returns the push notification mode and VAPID public key if available.
    This endpoint is public (no auth) so clients can check before subscribing.
    """
    result = {
        "mode": config.push_notifications,
        "enabled": config.push_notifications == "full" and push_manager is not None and push_manager.is_enabled,
        "vapid_public_key": None,
    }

    if push_manager and push_manager.is_enabled:
        result["vapid_public_key"] = push_manager.public_key

    return result


@app.post("/api/push/subscribe")
async def push_subscribe(request: Request, user: UserContext = Depends(require_auth)):
    """
    Subscribe to push notifications.

    Body should contain:
    - endpoint: Push service URL
    - keys.p256dh: Client public key (base64)
    - keys.auth: Auth secret (base64)
    - chat_ref: Optional chat ref for chat-specific subscriptions
    """
    if not push_manager or not push_manager.is_enabled:
        raise HTTPException(status_code=400, detail="Push notifications not enabled. Set PUSH_NOTIFICATIONS=full")

    try:
        data = await request.json()

        endpoint = data.get("endpoint")
        keys = data.get("keys", {})
        p256dh = keys.get("p256dh")
        auth = keys.get("auth")
        chat_ref = data.get("chat_ref")

        if not endpoint or not p256dh or not auth:
            raise HTTPException(status_code=400, detail="Missing required subscription data")

        # The 7.x field is refused rather than ignored: silently dropping a
        # scoping request would store a GLOBAL subscription — a widening.
        if data.get("chat_id") is not None:
            raise HTTPException(status_code=400, detail="chat_id is no longer accepted; send chat_ref")

        from .push import validate_push_endpoint

        # validate_push_endpoint resolves the hostname (blocking DNS lookup), so it
        # runs off the event loop. This endpoint is reachable without auth when
        # ALLOW_ANONYMOUS_VIEWER is set, so bound the resolution: a hostile host that
        # stalls DNS must fail fast (reject) rather than tie up an executor worker.
        try:
            endpoint_ok = await asyncio.wait_for(asyncio.to_thread(validate_push_endpoint, endpoint), timeout=5.0)
        except TimeoutError:
            endpoint_ok = False
        if not endpoint_ok:
            logger.warning("Rejected push subscription with invalid endpoint")
            raise HTTPException(status_code=400, detail="Invalid subscription endpoint")

        # A chat-scoped subscription resolves + entitles through the SAME
        # resolver as every route: forbidden/unknown/malformed refs 404 alike.
        chat_ctx: ChatContext | None = None
        if chat_ref:
            chat_ctx = await _resolve_chat_ref(str(chat_ref), user)

        user_agent = request.headers.get("user-agent", "")[:500]

        success = await push_manager.subscribe(
            endpoint=endpoint,
            p256dh=p256dh,
            auth=auth,
            chat_id=chat_ctx.chat_id if chat_ctx else None,
            user_agent=user_agent,
            username=user.username,
            allowed_accounts=sorted(user.allowed_accounts) if user.allowed_accounts is not None else None,
            allowed_chat_refs=sorted(user.allowed_chat_refs) if user.allowed_chat_refs is not None else None,
        )

        if success:
            return {"status": "subscribed", "chat_ref": chat_ctx.ref if chat_ctx else None}
        else:
            raise HTTPException(status_code=500, detail="Failed to store subscription")

    except json.JSONDecodeError:
        raise HTTPException(status_code=400, detail="Invalid JSON")
    except HTTPException:
        raise
    except Exception as e:
        logger.error(f"Push subscribe error: {e}")
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")


@app.post("/api/push/unsubscribe")
async def push_unsubscribe(request: Request, user: UserContext = Depends(require_auth)):
    """
    Unsubscribe from push notifications.

    Body should contain:
    - endpoint: Push service URL to unsubscribe
    """
    if not push_manager:
        raise HTTPException(status_code=400, detail="Push notifications not enabled")

    try:
        data = await request.json()
        endpoint = data.get("endpoint")

        if not endpoint:
            raise HTTPException(status_code=400, detail="Missing endpoint")

        success = await push_manager.unsubscribe(endpoint, username=user.username)
        return {"status": "unsubscribed" if success else "not_found"}

    except json.JSONDecodeError:
        raise HTTPException(status_code=400, detail="Invalid JSON")
    except HTTPException:
        raise
    except Exception as e:
        logger.error(f"Push unsubscribe error: {e}")
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")


@app.post("/internal/push")
async def internal_push(request: Request):
    """
    Internal endpoint for SQLite real-time push notifications.

    The backup/listener container POSTs to this endpoint when using SQLite,
    and this broadcasts to connected WebSocket clients.

    For PostgreSQL, use LISTEN/NOTIFY instead (auto-detected).

    Access is restricted to loopback and private (RFC1918/Docker) IPs.
    Split-container SQLite setups use VIEWER_HOST/VIEWER_PORT to push
    from the backup container to the viewer container over Docker networks.

    If INTERNAL_PUSH_SECRET is set, it must be provided as a bearer token.
    This prevents co-tenant containers from spoofing live events.
    """
    import ipaddress

    client_host = request.client.host if request.client else None

    # Accept from loopback + private IPs (Docker internal, RFC1918)
    is_allowed = False
    is_loopback = False
    if client_host:
        try:
            ip = ipaddress.ip_address(client_host)
            is_loopback = ip.is_loopback
            is_allowed = is_loopback or ip.is_private
        except ValueError:
            pass

    if not is_allowed:
        logger.warning(f"Rejected /internal/push from non-private IP: {client_host}")
        raise HTTPException(status_code=403, detail="Forbidden")

    # Require a shared secret for non-loopback private/Docker networks. Loopback
    # stays usable for single-container/local setups.
    push_secret = resolve_internal_push_secret(getattr(db.db_manager, "database_url", None) if db else None)
    if not is_loopback and not push_secret:
        logger.warning(f"Rejected /internal/push from {client_host}: INTERNAL_PUSH_SECRET is required")
        raise HTTPException(status_code=403, detail="INTERNAL_PUSH_SECRET required")
    if push_secret:
        auth_header = request.headers.get("Authorization", "")
        if not secrets.compare_digest(auth_header, f"Bearer {push_secret}"):
            logger.warning(f"Rejected /internal/push: invalid or missing secret from {client_host}")
            raise HTTPException(status_code=403, detail="Forbidden")

    try:
        payload = await request.json()
        if realtime_listener:
            await realtime_listener.handle_http_push(payload)
        return {"status": "ok"}
    except Exception as e:
        logger.warning(f"Error handling internal push: {e}")
        # A 500, not a 200 with an error body: the backup's notifier counts a
        # 200 as delivered and would re-arm its once-per-outage warning on it.
        return JSONResponse({"status": "error", "detail": "Internal push processing failed"}, status_code=500)


# ============================================================================
# Signed transcription callback (docs/TRANSCRIPTION.md, slice 5)
# ============================================================================
# akou posts each job's outcome here, signed per Standard Webhooks. The route
# trusts nothing about the source address and declares no require_auth: the
# signature is the authentication. It exists only when the viewer holds
# TRANSCRIPTION_WEBHOOK_SECRET, and the viewer never makes an outbound request
# for it: a delivery that carries ``result_url`` instead of the text writes
# nothing and the backup's straggler poll fetches the result.

TRANSCRIPTION_CALLBACK_PATH = "/api/transcriptions/callback"
TRANSCRIPTION_CALLBACK_MAX_BYTES = 256 * 1024
_TRANSCRIPTION_CALLBACK_HEADERS = ("webhook-id", "webhook-timestamp", "webhook-signature")
_transcription_webhook_key: bytes | None = None


async def _read_capped_body(request: Request, limit: int) -> bytes | None:
    """The raw body, or None once it passes ``limit`` bytes; stops reading there."""
    chunks: list[bytes] = []
    size = 0
    async for chunk in request.stream():
        size += len(chunk)
        if size > limit:
            return None
        chunks.append(chunk)
    return b"".join(chunks)


async def transcription_callback(request: Request):
    """Verify one delivery from akou and store its outcome; 204 whenever it was genuine.

    Checks run before the body is parsed, cheapest first: the three
    Standard Webhooks headers (400), the size cap on ``Content-Length``
    and on the streamed read for a body sent without one (413), then the
    five-minute timestamp window and the HMAC over the raw body (401).
    A genuine delivery fills every open row for ``data.metadata.content_hash``
    under the row rule, so a replay, an unknown event type and a hash no
    open row carries all answer 204 and write nothing. Each filled row is
    pushed to the chat's sockets in-process with ids and status only.
    """
    key = _transcription_webhook_key
    if key is None:
        raise HTTPException(status_code=404, detail="Not Found")
    headers = [request.headers.get(name, "") for name in _TRANSCRIPTION_CALLBACK_HEADERS]
    if not all(headers):
        raise HTTPException(status_code=400, detail="Missing webhook headers")
    webhook_id, timestamp, signature = headers
    declared = request.headers.get("content-length")
    if declared is not None:
        try:
            too_large = int(declared) > TRANSCRIPTION_CALLBACK_MAX_BYTES
        except ValueError:
            raise HTTPException(status_code=400, detail="Invalid Content-Length") from None
        if too_large:
            raise HTTPException(status_code=413, detail="Payload too large")
    body = await _read_capped_body(request, TRANSCRIPTION_CALLBACK_MAX_BYTES)
    if body is None:
        raise HTTPException(status_code=413, detail="Payload too large")
    reason = verify_webhook(key, webhook_id, timestamp, signature, body)
    if reason is not None:
        logger.warning(f"Rejected transcription callback: {reason}")
        raise HTTPException(status_code=401, detail="Invalid signature")

    try:
        event = json.loads(body)
    except ValueError:
        raise HTTPException(status_code=400, detail="Invalid JSON") from None
    data = event_data(event) if isinstance(event, dict) else None
    if data is None or db is None:
        return Response(status_code=204)
    server = await db.get_transcription_server()
    engine_version = server["version"] if server and server.get("name") == "akou" else None
    filled = await apply_job_outcome(db, data, engine_version=engine_version)
    for row in filled:
        media = await db.get_media_by_id(row["media_id"], account_id=row["account_id"])
        if media is None or media.get("chat_id") is None:
            continue
        payload = {
            "type": "transcript",
            "chat_id": media["chat_id"],
            "account_id": row["account_id"],
            "data": {
                "account_id": row["account_id"],
                "chat_id": media["chat_id"],
                "message_id": media.get("message_id"),
                "media_id": row["media_id"],
                "transcript_id": row["id"],
                "status": row["status"],
            },
        }
        try:
            await handle_realtime_notification(payload)
        except Exception as e:
            logger.debug(f"Transcript broadcast failed: {type(e).__name__}")
    return Response(status_code=204)


def install_transcription_callback(target_app: FastAPI, secret: Any) -> bool:
    """Register the callback route when ``secret`` is a usable ``whsec_`` secret; True when it did."""
    global _transcription_webhook_key
    key = webhook_key(secret)
    if key is None:
        return False
    _transcription_webhook_key = key
    target_app.add_api_route(
        TRANSCRIPTION_CALLBACK_PATH,
        transcription_callback,
        methods=["POST"],
        status_code=204,
        include_in_schema=False,
    )
    return True


if getattr(config, "transcription_enabled", False) is True:
    install_transcription_callback(app, getattr(config, "transcription_webhook_secret", ""))


# Cache chat stats to avoid re-running 3 aggregate queries on every chat open.
# Keyed by (account_id, chat_id): a chat id alone repeats across accounts.
_chat_stats_cache: dict[tuple[int, int], tuple[float, dict]] = {}
CHAT_STATS_CACHE_TTL_SECONDS = 60


def _get_cached_chat_stats(key: tuple[int, int]) -> dict | None:
    """Return cached stats for (account_id, chat_id) if still fresh, else None."""
    entry = _chat_stats_cache.get(key)
    if entry is None:
        return None
    cached_at, stats = entry
    if time.monotonic() - cached_at > CHAT_STATS_CACHE_TTL_SECONDS:
        _chat_stats_cache.pop(key, None)
        return None
    return stats


def _set_cached_chat_stats(key: tuple[int, int], stats: dict) -> None:
    _chat_stats_cache[key] = (time.monotonic(), stats)


@app.get("/api/chats/{chat_ref}/stats")
async def get_chat_stats(chat: ChatContext = Depends(require_chat)):
    """Get statistics for a specific chat (message count, media files, size).

    Resolution + entitlement run in the dependency, before any cache lookup, so
    a cache hit never bypasses access control.
    """
    cache_key = (chat.account_id, chat.chat_id)
    cached = _get_cached_chat_stats(cache_key)
    if cached is not None:
        return cached

    try:
        stats = await db.get_chat_stats(chat.chat_id, account_id=chat.account_id, with_kept_changes=True)
        _set_cached_chat_stats(cache_key, stats)
        return stats
    except Exception as e:
        logger.error(f"Error getting chat stats: {type(e).__name__}")
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")


@app.get("/api/chats/{chat_ref}/messages/by-date")
async def get_message_by_date(
    chat: ChatContext = Depends(require_chat),
    user: UserContext = Depends(require_auth),
    date: str = Query(..., description="Date in YYYY-MM-DD format"),
    timezone: str = Query(None, description="Timezone for date interpretation (e.g., 'Europe/Madrid')"),
    topic_id: int | None = None,
):
    """
    Find the first message on or after a specific date for navigation.
    Used by the date picker to jump to a specific date.
    """
    if timezone is not None:
        if len(timezone) > 255:
            raise HTTPException(status_code=400, detail="Invalid timezone")
        try:
            user_tz = ZoneInfo(timezone)
        except ZoneInfoNotFoundError, ValueError:
            raise HTTPException(status_code=400, detail="Invalid timezone")
    else:
        try:
            user_tz = ZoneInfo(config.viewer_timezone or "UTC")
        except ZoneInfoNotFoundError, ValueError:
            user_tz = UTC

    try:
        # Parse date string (YYYY-MM-DD) as a date in the user's timezone
        naive_date = datetime.strptime(date, "%Y-%m-%d")
    except ValueError:
        raise HTTPException(status_code=400, detail="Invalid date format. Use YYYY-MM-DD")
    if not 2 <= naive_date.year <= 9998:
        raise HTTPException(status_code=400, detail="Invalid date format. Use YYYY-MM-DD")

    try:
        # Create timezone-aware datetime at start of day in user's timezone
        local_start_of_day = naive_date.replace(hour=0, minute=0, second=0, microsecond=0, tzinfo=user_tz)
        # Convert to UTC for database query
        target_date = local_start_of_day.astimezone(UTC).replace(tzinfo=None)
    except OverflowError, ValueError:
        raise HTTPException(status_code=400, detail="Invalid date format. Use YYYY-MM-DD")

    try:
        senders = await _sender_source(user)
        message = await db.find_message_by_date_with_joins(
            chat.chat_id, target_date, topic_id, account_id=chat.account_id, senders=senders
        )

        if not message:
            raise HTTPException(status_code=404, detail="No messages found for this date")

        await _attach_transcripts([message], chat)
        _attach_message_payload_urls([message], chat, await _sender_photos([message], chat, senders))
        await _mask_unentitled_sender_accounts([message], user)
        if user.no_download:
            _strip_original_media_paths([message])
        return message
    except HTTPException:
        raise
    except Exception as e:
        logger.error(f"Error finding message by date: {type(e).__name__}")
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")


@app.get("/api/chats/{chat_ref}/messages/dates")
async def get_message_dates(
    chat: ChatContext = Depends(require_chat),
    month: str = Query(..., description="Month in YYYY-MM format"),
    timezone: str = Query(..., description="IANA timezone"),
    topic_id: int | None = None,
):
    """Return the local calendar dates containing messages in a month."""
    try:
        month_start = datetime.strptime(month, "%Y-%m")
    except OverflowError, ValueError:
        raise HTTPException(status_code=400, detail="Invalid month format. Use YYYY-MM")
    if f"{month_start.year:04d}-{month_start.month:02d}" != month or not 2 <= month_start.year <= 9998:
        raise HTTPException(status_code=400, detail="Invalid month format. Use YYYY-MM")

    if len(timezone) > 255:
        raise HTTPException(status_code=400, detail="Invalid timezone")
    try:
        user_tz = ZoneInfo(timezone)
    except ZoneInfoNotFoundError, ValueError:
        raise HTTPException(status_code=400, detail="Invalid timezone")

    try:
        if month_start.month == 12:
            next_month = datetime(month_start.year + 1, 1, 1)
        else:
            next_month = datetime(month_start.year, month_start.month + 1, 1)

        day_ranges: list[tuple[str, datetime, datetime]] = []
        current_day = month_start
        while current_day < next_month:
            following_day = current_day + timedelta(days=1)
            local_start = datetime(
                current_day.year,
                current_day.month,
                current_day.day,
                tzinfo=user_tz,
            )
            local_end = datetime(
                following_day.year,
                following_day.month,
                following_day.day,
                tzinfo=user_tz,
            )
            day_ranges.append(
                (
                    f"{current_day.year:04d}-{current_day.month:02d}-{current_day.day:02d}",
                    local_start.astimezone(UTC).replace(tzinfo=None),
                    local_end.astimezone(UTC).replace(tzinfo=None),
                )
            )
            current_day = following_day
    except OverflowError, ValueError:
        raise HTTPException(status_code=400, detail="Invalid month format. Use YYYY-MM")

    try:
        dates = await db.get_message_dates(chat.chat_id, day_ranges, topic_id, account_id=chat.account_id)
        return JSONResponse(
            content={
                "month": month,
                "timezone": timezone,
                "topic_id": topic_id,
                "dates": dates,
            },
            headers={"Cache-Control": "private, no-store"},
        )
    except Exception as e:
        logger.error("Error fetching message dates (%s)", type(e).__name__)
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")


@app.get("/api/chats/{chat_ref}/export")
async def export_chat(
    chat: ChatContext = Depends(require_chat),
    user: UserContext = Depends(require_auth),
    from_date: str | None = Query(None, alias="from"),
    to_date: str | None = Query(None, alias="to"),
    changed_since: str | None = Query(None),
    # Annotated, so a direct call (the tests do) gets plain defaults, not Query objects.
    export_format: Annotated[str, Query(alias="format")] = "json",
    media: Annotated[str | None, Query()] = None,
    max_file_mb: Annotated[str | None, Query()] = None,
    players: Annotated[str | None, Query()] = None,
):
    """Export chat history to JSON, or to HTML pages in a ZIP, optionally windowed by date.

    ``from`` is inclusive; ``to`` is inclusive of the named day when given as
    a bare date (internally an exclusive next-midnight bound) and exclusive
    when given as a full timestamp. Both accept ISO 8601, tz-aware or naive.
    ``changed_since`` keeps only the messages whose archive record changed at
    or after that instant (naive means UTC), each with its whole history.

    ``format=html`` answers a ZIP of HTML pages that open offline
    (``export_html``). ``media`` names the media kinds it copies (none when
    absent), ``max_file_mb`` the per-file limit (1 to 3900, default 50) and
    ``players`` whether audio and video play inside the page (default true).
    Those three are refused with JSON, which takes exactly the old path.
    """
    if user.no_download:
        raise HTTPException(status_code=403, detail="Downloads disabled for this account")

    try:
        html_options = chat_export.parse_export_options(export_format, media, max_file_mb, players)
        window = chat_export.parse_export_window(from_date, to_date, changed_since)
    except chat_export.ExportArgumentError as e:
        raise HTTPException(status_code=400, detail=str(e)) from None

    try:
        chat_row = await db.get_chat_by_id(chat.chat_id, account_id=chat.account_id)
        if not chat_row:
            raise HTTPException(status_code=404, detail="Chat not found")

        _chat_name, safe_name = chat_export.export_names(chat_row)
        filename = chat_export.export_filename(safe_name, "json")

        senders = await _sender_source(user)
        if html_options is not None:
            return _html_export_response(chat, chat_row, safe_name, html_options, window, senders)

        # RFC 5987 encoding for non-ASCII filenames
        encoded_filename = quote(filename)
        return StreamingResponse(
            chat_export.iter_export_json(
                db, chat_row, window, chat_id=chat.chat_id, account_id=chat.account_id, senders=senders
            ),
            media_type="application/json; charset=utf-8",
            headers={
                "Content-Disposition": f"attachment; filename*=UTF-8''{encoded_filename}",
                # A whole chat: no browser or proxy may keep it for a later request.
                "Cache-Control": "private, no-store",
            },
        )
    except HTTPException:
        raise
    except Exception as e:
        logger.error(f"Error exporting chat: {type(e).__name__}")
        if _is_db_connection_error(e):
            raise HTTPException(status_code=503, detail="Database temporarily unavailable")
        raise HTTPException(status_code=500, detail="Internal server error")


def _export_media_source(file_path: str | None):
    """The real file behind a media row's stored path, inside the media root, or None."""
    return chat_export.media_source(file_path, _media_root)


async def _export_poster(media: dict, _source: Path, may_generate: bool) -> Path | None:
    """The viewer's own thumbnail of a video, from the trusted cache, as the export's poster."""
    global _thumb_cache_dir
    if not _media_root:
        return None
    from .thumbnails import resolve_cache_dir

    if _thumb_cache_dir is None:
        _thumb_cache_dir = resolve_cache_dir(_media_root)
    return await chat_export.media_poster(media, _media_root, _thumb_cache_dir, may_generate)


def _html_export_response(chat, chat_row, safe_name, options, window, senders) -> StreamingResponse:
    """The HTML export: a streamed ZIP, always an attachment, never an HTML document on this origin."""
    tz = chat_export.export_timezone(config.viewer_timezone)
    pieces = chat_export.iter_export_html(
        db,
        chat_row,
        options,
        window,
        chat_id=chat.chat_id,
        account_id=chat.account_id,
        senders=senders,
        resolve_media=_export_media_source,
        poster=_export_poster if _media_root else None,
        tz=tz,
    )

    async def stream():
        try:
            # Spooled first: the database snapshot closes before the download starts.
            async for piece in pieces:
                yield piece
        except Exception as e:
            # The response is already under way: ending it here leaves a ZIP
            # with no central directory, which every unzip refuses.
            logger.error(f"Error exporting chat as HTML: {type(e).__name__}")
            raise

    filename = quote(chat_export.export_filename(safe_name, "html"))
    return StreamingResponse(
        stream(),
        media_type="application/zip",
        headers={
            "Content-Disposition": f"attachment; filename*=UTF-8''{filename}",
            "Cache-Control": "private, no-store",
        },
    )


# ============================================================================
# Admin Endpoints (v7.0.0) — Master-only viewer account management
# ============================================================================


def _reject_legacy_grant_key(data: dict) -> None:
    """Refuse a 7.x ``allowed_chat_ids`` in an admin write, loudly.

    Ignoring it would create/leave the identity UNRESTRICTED — a widening the
    caller did not ask for. The error names the replacement so an old client
    fails toward the fix, not toward full access.
    """
    if "allowed_chat_ids" in data:
        raise HTTPException(status_code=400, detail="allowed_chat_ids is no longer accepted; send allowed_chat_refs")


def _refs_grant_json(value) -> str | None:
    """Validate an ``allowed_chat_refs`` payload: None, or a list of ref strings."""
    if value is None:
        return None
    if not isinstance(value, list) or not all(isinstance(ref, str) and 0 < len(ref) <= 64 for ref in value):
        raise HTTPException(status_code=400, detail="Invalid chat ref format")
    return json.dumps(sorted(set(value)))


def _accounts_grant_json(value) -> str | None:
    """Validate an ``allowed_accounts`` payload: None, or a list of account ids."""
    if value is None:
        return None
    if not isinstance(value, list):
        raise HTTPException(status_code=400, detail="Invalid account id format")
    try:
        accounts = sorted({int(account) for account in value})
    except TypeError, ValueError:
        raise HTTPException(status_code=400, detail="Invalid account id format")
    return json.dumps(accounts)


def _grant_list(raw: str | None, element_type: type) -> list | None:
    """Render a stored grant column for an admin response (unreadable → [], as enforced)."""
    parsed = parse_entitlement_column(raw, element_type)
    return sorted(parsed) if parsed is not None else None


@app.get("/api/admin/viewers")
async def list_viewers(user: UserContext = Depends(require_master)):
    """List all viewer accounts."""
    viewers = await db.get_all_viewer_accounts()
    safe = []
    for v in viewers:
        safe.append(
            {
                "id": v["id"],
                "username": v["username"],
                "allowed_accounts": _grant_list(v.get("allowed_accounts"), int),
                "allowed_chat_refs": _grant_list(v.get("allowed_chat_refs"), str),
                "is_active": v["is_active"],
                "no_download": v.get("no_download", 0),
                "created_by": v["created_by"],
                "created_at": v["created_at"],
                "updated_at": v["updated_at"],
            }
        )
    return {"viewers": safe}


@app.post("/api/admin/viewers")
async def create_viewer(request: Request, user: UserContext = Depends(require_master)):
    """Create a new viewer account."""
    try:
        data = await request.json()
    except Exception:
        raise HTTPException(status_code=400, detail="Invalid JSON")

    _reject_legacy_grant_key(data)
    username = data.get("username", "").strip()
    password = data.get("password", "").strip()
    is_active = 1 if data.get("is_active", 1) else 0
    viewer_no_download = 1 if data.get("no_download", 0) else 0

    if not username or len(username) < 3:
        raise HTTPException(status_code=400, detail="Username must be at least 3 characters")
    if not password or len(password) < 8:
        raise HTTPException(status_code=400, detail="Password must be at least 8 characters")
    if AUTH_ENABLED and VIEWER_USERNAME and username.lower() == VIEWER_USERNAME.lower():
        raise HTTPException(status_code=409, detail="Username conflicts with master account")

    existing = await db.get_viewer_by_username(username)
    if existing:
        raise HTTPException(status_code=409, detail="Username already exists")

    salt = secrets.token_hex(32)
    password_hash = await asyncio.to_thread(_hash_password, password, salt)

    accounts_json = _accounts_grant_json(data.get("allowed_accounts"))
    refs_json = _refs_grant_json(data.get("allowed_chat_refs"))
    restricted = accounts_json is not None or refs_json is not None

    account = await db.create_viewer_account(
        username=username,
        password_hash=password_hash,
        salt=salt,
        # Rollback tombstone: "[]" denies under a 7.x binary too; never NULL
        # for a restricted viewer. 8.0 code does not read this column.
        allowed_chat_ids="[]" if restricted else None,
        allowed_accounts=accounts_json,
        allowed_chat_refs=refs_json,
        created_by=user.username,
        is_active=is_active,
        no_download=viewer_no_download,
    )

    await db.create_audit_log(
        username=user.username,
        role="master",
        action="viewer_created",
        endpoint="/api/admin/viewers",
        ip_address=request.client.host if request.client else None,
    )

    return {
        "id": account["id"],
        "username": account["username"],
        "allowed_accounts": _grant_list(accounts_json, int),
        "allowed_chat_refs": _grant_list(refs_json, str),
        "is_active": account["is_active"],
        "no_download": account["no_download"],
    }


@app.put("/api/admin/viewers/{viewer_id}")
async def update_viewer(viewer_id: int, request: Request, user: UserContext = Depends(require_master)):
    """Update a viewer account. Invalidates their existing sessions."""
    try:
        data = await request.json()
    except Exception:
        raise HTTPException(status_code=400, detail="Invalid JSON")

    _reject_legacy_grant_key(data)
    existing = await db.get_viewer_account(viewer_id)
    if not existing:
        raise HTTPException(status_code=404, detail="Viewer not found")

    updates = {}
    if "password" in data and data["password"]:
        pwd = data["password"].strip()
        if len(pwd) < 8:
            raise HTTPException(status_code=400, detail="Password must be at least 8 characters")
        salt = secrets.token_hex(32)
        updates["password_hash"] = await asyncio.to_thread(_hash_password, pwd, salt)
        updates["salt"] = salt

    if "allowed_accounts" in data:
        updates["allowed_accounts"] = _accounts_grant_json(data["allowed_accounts"])
    if "allowed_chat_refs" in data:
        updates["allowed_chat_refs"] = _refs_grant_json(data["allowed_chat_refs"])
    if "allowed_accounts" in data or "allowed_chat_refs" in data:
        # Keep the rollback tombstone in step with the FINAL grant state, so a
        # viewer widened to unrestricted loses the "[]" and a narrowed one
        # gains it (checking the reverse of the create path).
        final_accounts = updates.get("allowed_accounts", existing.get("allowed_accounts"))
        final_refs = updates.get("allowed_chat_refs", existing.get("allowed_chat_refs"))
        updates["allowed_chat_ids"] = "[]" if (final_accounts is not None or final_refs is not None) else None

    if "is_active" in data:
        updates["is_active"] = 1 if data["is_active"] else 0

    if "no_download" in data:
        updates["no_download"] = 1 if data["no_download"] else 0

    if not updates:
        raise HTTPException(status_code=400, detail="No fields to update")

    account = await db.update_viewer_account(viewer_id, **updates)
    await _invalidate_user_sessions(existing["username"])

    await db.create_audit_log(
        username=user.username,
        role="master",
        action=f"viewer_updated:{existing['username']}",
        endpoint=f"/api/admin/viewers/{viewer_id}",
        ip_address=request.client.host if request.client else None,
    )

    return {
        "id": account["id"],
        "username": account["username"],
        "allowed_accounts": _grant_list(account.get("allowed_accounts"), int),
        "allowed_chat_refs": _grant_list(account.get("allowed_chat_refs"), str),
        "is_active": account["is_active"],
    }


@app.delete("/api/admin/viewers/{viewer_id}")
async def delete_viewer(viewer_id: int, request: Request, user: UserContext = Depends(require_master)):
    """Delete a viewer account and invalidate their sessions."""
    existing = await db.get_viewer_account(viewer_id)
    if not existing:
        raise HTTPException(status_code=404, detail="Viewer not found")

    await _invalidate_user_sessions(existing["username"])
    await db.delete_viewer_account(viewer_id)

    await db.create_audit_log(
        username=user.username,
        role="master",
        action=f"viewer_deleted:{existing['username']}",
        endpoint=f"/api/admin/viewers/{viewer_id}",
        ip_address=request.client.host if request.client else None,
    )

    return {"success": True}


@app.get("/api/admin/chats")
async def admin_list_chats(user: UserContext = Depends(require_master)):
    """List all chats for the admin chat picker (includes user metadata for display)."""
    chats = await db.get_all_chats()
    result = []
    for c in chats:
        title = c.get("title")
        if not title:
            parts = [c.get("first_name", ""), c.get("last_name", "")]
            title = " ".join(p for p in parts if p) or c.get("username") or str(c["id"])
        result.append(
            {
                "id": c["id"],
                "ref": c.get("ref"),
                "account_id": c.get("account_id"),
                "title": title,
                "type": c.get("type"),
                "username": c.get("username"),
                "first_name": c.get("first_name"),
                "last_name": c.get("last_name"),
                "account_deleted_at": c.get("account_deleted_at"),
            }
        )
    return {"chats": result}


@app.get("/api/admin/audit")
async def get_audit_log(
    limit: int = Query(100, ge=1, le=500),
    offset: int = Query(0, ge=0),
    username: str | None = Query(None),
    action: str | None = Query(None),
    user: UserContext = Depends(require_master),
):
    """Get paginated audit log entries with optional username and action filters."""
    logs = await db.get_audit_logs(limit=limit, offset=offset, username=username, action=action)
    return {"logs": logs, "limit": limit, "offset": offset}


# ============================================================================
# Share Token Admin Endpoints (v7.2.0) — Master-only token management
# ============================================================================


@app.get("/api/admin/tokens")
async def list_tokens(user: UserContext = Depends(require_master)):
    """List all share tokens."""
    tokens = await db.get_all_viewer_tokens()
    safe = []
    for t in tokens:
        safe.append(
            {
                "id": t["id"],
                "label": t["label"],
                "created_by": t["created_by"],
                "allowed_accounts": _grant_list(t.get("allowed_accounts"), int),
                "allowed_chat_refs": _grant_list(t.get("allowed_chat_refs"), str),
                "is_revoked": t["is_revoked"],
                "no_download": t["no_download"],
                "expires_at": t["expires_at"],
                "last_used_at": t["last_used_at"],
                "use_count": t["use_count"],
                "created_at": t["created_at"],
            }
        )
    return {"tokens": safe}


@app.post("/api/admin/tokens")
async def create_token(request: Request, user: UserContext = Depends(require_master)):
    """Create a new share token. Returns the plaintext token only once."""
    try:
        data = await request.json()
    except Exception:
        raise HTTPException(status_code=400, detail="Invalid JSON")

    _reject_legacy_grant_key(data)
    label = (data.get("label") or "").strip() or None
    allowed_chat_refs = data.get("allowed_chat_refs")
    no_download = 1 if data.get("no_download") else 0
    expires_at = None
    if data.get("expires_at"):
        try:
            expires_at = datetime.fromisoformat(data["expires_at"].replace("Z", "+00:00"))
        except ValueError:
            raise HTTPException(status_code=400, detail="Invalid expires_at format. Use ISO 8601.")
        # Expiry is compared against naive UTC — convert the instant, never just relabel it
        if expires_at.tzinfo:
            expires_at = expires_at.astimezone(UTC)
        expires_at = expires_at.replace(tzinfo=None)

    # A share token is ALWAYS scoped: no refs, no token.
    if not allowed_chat_refs or not isinstance(allowed_chat_refs, list):
        raise HTTPException(status_code=400, detail="allowed_chat_refs is required (list of chat refs)")
    refs_json = _refs_grant_json(allowed_chat_refs)

    # Generate token: 32 bytes = 64 hex chars
    plaintext_token = secrets.token_hex(32)
    salt = secrets.token_hex(32)
    token_hash = await asyncio.to_thread(_hash_token, plaintext_token, salt)

    token_record = await db.create_viewer_token(
        label=label,
        token_hash=token_hash,
        token_salt=salt,
        created_by=user.username,
        # NOT NULL rollback tombstone: under a 7.x binary this token grants nothing.
        allowed_chat_ids="[]",
        allowed_chat_refs=refs_json,
        no_download=no_download,
        expires_at=expires_at,
    )

    await db.create_audit_log(
        username=user.username,
        role="master",
        action=f"token_created:{token_record['id']}",
        endpoint="/api/admin/tokens",
        ip_address=request.client.host if request.client else None,
    )

    return {
        "id": token_record["id"],
        "label": token_record["label"],
        "token": plaintext_token,  # Only returned once at creation time
        "allowed_chat_refs": _grant_list(refs_json, str),
        "no_download": token_record["no_download"],
        "expires_at": token_record["expires_at"],
        "created_at": token_record["created_at"],
    }


@app.put("/api/admin/tokens/{token_id}")
async def update_token(token_id: int, request: Request, user: UserContext = Depends(require_master)):
    """Update a share token (label, allowed_chat_refs, is_revoked, no_download)."""
    try:
        data = await request.json()
    except Exception:
        raise HTTPException(status_code=400, detail="Invalid JSON")

    _reject_legacy_grant_key(data)
    updates = {}
    if "label" in data:
        updates["label"] = (data["label"] or "").strip() or None
    if "allowed_chat_refs" in data:
        allowed = data["allowed_chat_refs"]
        if allowed is None or not isinstance(allowed, list) or not allowed:
            raise HTTPException(status_code=400, detail="allowed_chat_refs must be a non-empty list")
        updates["allowed_chat_refs"] = _refs_grant_json(allowed)
        updates["allowed_chat_ids"] = "[]"  # keep the rollback tombstone denying
    if "is_revoked" in data:
        updates["is_revoked"] = 1 if data["is_revoked"] else 0
    if "no_download" in data:
        updates["no_download"] = 1 if data["no_download"] else 0

    if not updates:
        raise HTTPException(status_code=400, detail="No fields to update")

    updated = await db.update_viewer_token(token_id, **updates)
    if not updated:
        raise HTTPException(status_code=404, detail="Token not found")

    # Invalidate all active sessions from this token when scope/access changes
    scope_changed = any(k in updates for k in ("is_revoked", "allowed_chat_refs", "no_download"))
    if scope_changed:
        await _invalidate_token_sessions(token_id)

    await db.create_audit_log(
        username=user.username,
        role="master",
        action=f"token_updated:{token_id}",
        endpoint=f"/api/admin/tokens/{token_id}",
        ip_address=request.client.host if request.client else None,
    )

    return {
        "id": updated["id"],
        "label": updated["label"],
        "allowed_chat_refs": _grant_list(updated.get("allowed_chat_refs"), str),
        "is_revoked": updated["is_revoked"],
        "no_download": updated["no_download"],
        "expires_at": updated["expires_at"],
    }


@app.delete("/api/admin/tokens/{token_id}")
async def delete_token(token_id: int, request: Request, user: UserContext = Depends(require_master)):
    """Delete a share token permanently and invalidate all its active sessions."""
    await _invalidate_token_sessions(token_id)
    deleted = await db.delete_viewer_token(token_id)
    if not deleted:
        raise HTTPException(status_code=404, detail="Token not found")

    await db.create_audit_log(
        username=user.username,
        role="master",
        action=f"token_deleted:{token_id}",
        endpoint=f"/api/admin/tokens/{token_id}",
        ip_address=request.client.host if request.client else None,
    )

    return {"success": True}


# ============================================================================
# End every session — Master-only
# ============================================================================


async def _keep_current_from_body(request: Request) -> bool:
    """Read ``keep_current`` from an optional JSON body. No body means False."""
    raw = await request.body()
    if not raw.strip():
        return False
    try:
        body = json.loads(raw)
    except ValueError:
        raise HTTPException(status_code=400, detail="Body must be JSON")
    if not isinstance(body, dict):
        raise HTTPException(status_code=400, detail="Body must be a JSON object")
    keep_current = body.get("keep_current", False)
    if not isinstance(keep_current, bool):
        raise HTTPException(status_code=400, detail="keep_current must be true or false")
    return keep_current


def _caller_session_token(user: UserContext, auth_cookie: str | None) -> str | None:
    """The session key the caller is logged in with, or None (proxy identity, no cookie)."""
    session = _sessions.get(auth_cookie) if auth_cookie else None
    if session is None or session.username != user.username:
        return None
    return auth_cookie


@app.post("/api/admin/sessions/end-all")
async def end_all_sessions(
    request: Request,
    keep_current: bool | None = None,
    user: UserContext = Depends(require_master),
    auth_cookie: str | None = Cookie(default=None, alias=AUTH_COOKIE_NAME),
):
    """End every viewer session: master, viewer accounts and share links.

    Deletes every row of viewer_sessions, empties this process's cache, closes
    the sockets of the ended sessions and deletes the push subscriptions of
    their users. The caller's own session ends too unless ``keep_current`` is
    true (query string or JSON body). Another viewer process on the same
    database drops its cached copies through _revalidate_cached_session.
    """
    if keep_current is None:
        keep_current = await _keep_current_from_body(request)
    caller_token = _caller_session_token(user, auth_cookie)
    keep_token = caller_token if keep_current else None

    deleted = await db.delete_all_sessions(keep_token=keep_token)
    # Read the cache after the delete: a session cached during that await has
    # no row left either, unless it was created after the DELETE, and such a
    # session is read back from the database on its next request.
    ended = {token: session.username for token, session in _sessions.items() if token != keep_token}
    ended.update(deleted)
    await _drop_cached_sessions(ended)
    for username in set(ended.values()):
        await _purge_push_subscriptions(username)

    # Best-effort: the sessions are already gone, so a failed audit write must
    # not turn this into an error that leaves the caller's cookie in place.
    try:
        await db.create_audit_log(
            username=user.username,
            role="master",
            action="sessions_ended_all:kept_current" if keep_token else "sessions_ended_all",
            endpoint="/api/admin/sessions/end-all",
            ip_address=request.client.host if request.client else None,
        )
    except Exception as e:
        logger.warning(f"Failed to write audit log ({type(e).__name__})")
    logger.info(f"Ended {len(ended)} viewer sessions by admin action")

    current_session_ended = caller_token is not None and keep_token is None
    response = JSONResponse({"success": True, "ended": len(ended), "current_session_ended": current_session_ended})
    if current_session_ended:
        response.delete_cookie(AUTH_COOKIE_NAME)
        response.headers["Clear-Site-Data"] = LOGOUT_CLEAR_SITE_DATA
    return response


# ============================================================================
# App Settings Endpoints (v7.2.0) — Master-only key-value configuration
# ============================================================================


@app.get("/api/admin/settings")
async def get_settings(user: UserContext = Depends(require_master)):
    """Get all app settings."""
    settings = await db.get_all_settings()
    return {"settings": settings}


@app.put("/api/admin/settings/{key}")
async def set_setting(key: str, request: Request, user: UserContext = Depends(require_master)):
    """Set an app setting value."""
    if not key or len(key) > 255:
        raise HTTPException(status_code=400, detail="Invalid key")

    try:
        data = await request.json()
        value = data.get("value")
    except Exception:
        raise HTTPException(status_code=400, detail="Invalid JSON")

    if value is None:
        raise HTTPException(status_code=400, detail="value is required")

    await db.set_setting(key, str(value))

    await db.create_audit_log(
        username=user.username,
        role="master",
        action=f"setting_updated:{key}",
        endpoint=f"/api/admin/settings/{key}",
        ip_address=request.client.host if request.client else None,
    )

    return {"key": key, "value": str(value)}


# ============================================================================
# Real-time WebSocket Endpoints (v5.0)
# ============================================================================


@app.get("/api/notifications/settings")
async def get_notification_settings(auth_cookie: str | None = Cookie(default=None, alias=AUTH_COOKIE_NAME)):
    """Get notification settings for the viewer."""
    if AUTH_ENABLED:
        session = (await _resolve_session(auth_cookie)) if auth_cookie else None
        if not session or time.time() - session.created_at > AUTH_SESSION_SECONDS:
            return {"enabled": False, "reason": "Not authenticated"}

    # Notifications enabled if:
    # - ENABLE_NOTIFICATIONS=true (legacy), OR
    # - PUSH_NOTIFICATIONS is 'basic' or 'full'
    notifications_active = config.enable_notifications or config.push_notifications in ("basic", "full")

    return {
        "enabled": notifications_active,
        "mode": config.push_notifications,  # off, basic, full
        "websocket_url": "/ws/updates",
    }


@app.websocket("/ws/updates")
async def websocket_endpoint(websocket: WebSocket):
    """
    WebSocket endpoint for real-time updates.

    Auth is enforced via cookie sent during WebSocket upgrade.
    Per-user chat filtering is applied to subscriptions.
    """
    if not _websocket_origin_allowed(websocket):
        await websocket.close(code=4003, reason="Forbidden origin")
        return

    # Validate auth before accepting, through the SAME resolver the HTTP routes
    # use: proxy header first, then the session cookie, then the anonymous
    # fallback. A socket that resolves to no principal is closed rather than
    # connected, and the ACL it carries is that principal's ACL.
    auth_cookie = websocket.cookies.get(AUTH_COOKIE_NAME)
    try:
        user_ctx = await _resolve_user_context(
            websocket.headers.get(AUTH_PROXY_HEADER) if _PROXY_AUTH_ENABLED else None,
            auth_cookie,
        )
    except HTTPException as exc:
        await websocket.close(code=4001, reason=exc.detail)
        return

    if not await ws_manager.connect(websocket, user_ctx, _socket_identity(user_ctx, auth_cookie)):
        return

    try:
        while True:
            data = await websocket.receive_json()
            action = data.get("action")

            if action == "subscribe":
                chat_ref = data.get("chat_ref")
                if isinstance(chat_ref, str) and chat_ref:
                    # The SAME resolver + entitlement as every HTTP route (the
                    # parity requirement): unknown, malformed and forbidden refs
                    # are denied identically, and a DB outage denies too.
                    try:
                        await _resolve_chat_ref(chat_ref, user_ctx)
                    except HTTPException:
                        await websocket.send_json({"type": "subscribe_denied", "chat_ref": chat_ref})
                    else:
                        if ws_manager.subscribe(websocket, chat_ref):
                            await websocket.send_json({"type": "subscribed", "chat_ref": chat_ref})
                        else:
                            # Entitled but over the per-connection cap.
                            await websocket.send_json(
                                {"type": "subscribe_denied", "chat_ref": chat_ref, "reason": "subscription_limit"}
                            )

            elif action == "unsubscribe":
                chat_ref = data.get("chat_ref")
                if isinstance(chat_ref, str) and chat_ref:
                    ws_manager.unsubscribe(websocket, chat_ref)
                    await websocket.send_json({"type": "unsubscribed", "chat_ref": chat_ref})

            elif action == "ping":
                await websocket.send_json({"type": "pong"})

    except WebSocketDisconnect:
        ws_manager.disconnect(websocket)
    except Exception as e:
        logger.error(f"WebSocket error: {e}")
        ws_manager.disconnect(websocket)


# ============================================================================
# Helper functions for broadcasting updates (called from listener)
# ============================================================================


async def broadcast_new_message(chat_id: int, message: dict, account_id: int | None = None) -> None:
    """Broadcast a new message to subscribed clients (frames are ref-addressed)."""
    chat = await _broadcast_chat_row(chat_id, account_id)
    if chat is None:
        return
    if isinstance(message, dict) and "raw_data" in message:
        message = {**message, "raw_data": _with_string_document_ids(message["raw_data"])}
    await ws_manager.broadcast_to_chat(chat, {"type": "new_message", "chat_ref": chat["ref"], "message": message})


async def broadcast_message_edit(
    chat_id: int,
    message_id: int,
    new_text: str,
    edit_date: str,
    account_id: int | None = None,
    entities: list | None = None,
) -> None:
    """Broadcast a message edit to subscribed clients (frames are ref-addressed).

    ``entities`` is the new text's formatting ([] for none); None leaves it out
    of the frame, and the viewer keeps the formatting it has.
    """
    chat = await _broadcast_chat_row(chat_id, account_id)
    if chat is None:
        return
    frame = {
        "type": "edit",
        "chat_ref": chat["ref"],
        "message_id": message_id,
        "new_text": new_text,
        "edit_date": edit_date,
    }
    if entities is not None:
        frame["entities"] = _string_document_ids(entities)
    await ws_manager.broadcast_to_chat(chat, frame)


async def broadcast_message_delete(
    chat_id: int,
    message_id: int,
    deletion_mode: str = "hard",
    deleted_at: str | None = None,
    account_id: int | None = None,
) -> None:
    """Broadcast a message deletion to subscribed clients (frames are ref-addressed)."""
    chat = await _broadcast_chat_row(chat_id, account_id)
    if chat is None:
        return
    await ws_manager.broadcast_to_chat(
        chat,
        {
            "type": "delete",
            "chat_ref": chat["ref"],
            "message_id": message_id,
            "deletion_mode": deletion_mode,
            "deleted_at": deleted_at,
        },
    )
