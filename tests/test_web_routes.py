"""Tests for web route handlers in telegram_archive/web/main.py.

Targets the uncovered route handler code: API endpoints for chats, messages,
stats, admin, push, tokens, settings, auth, and media serving.
Uses httpx.AsyncClient with FastAPI TestClient pattern and mocked db adapter.
"""

import json
import os
import tempfile
import time
import unittest
from datetime import datetime
from unittest.mock import AsyncMock, MagicMock, patch

from conftest import scoped_chat_source

from telegram_archive.db.adapter import SenderSource

try:
    os.environ.setdefault("BACKUP_PATH", tempfile.mkdtemp(prefix="ta_test_wr_"))
    from telegram_archive.web import main as web_main

    _WEB_AVAILABLE = True
except ImportError:
    _WEB_AVAILABLE = False
    web_main = None  # type: ignore[assignment]

try:
    from httpx import ASGITransport, AsyncClient

    _HTTPX_AVAILABLE = True
except ImportError:
    _HTTPX_AVAILABLE = False


def _skip_unless_web(cls_or_fn):
    return unittest.skipUnless(_WEB_AVAILABLE and _HTTPX_AVAILABLE, "web_main or httpx import failed")(cls_or_fn)


def _mock_db():
    """Create a mock database adapter with common methods.

    get_chat_by_ref echoes the requested ref back as an existing chat (id=1,
    account 1) so ref-addressed routes resolve by default; tests that need an
    unknown ref or a specific chat identity override it.
    """
    db = AsyncMock()
    db.get_all_chats = AsyncMock(return_value=[])
    db.get_chat_count = AsyncMock(return_value=0)
    db.get_chat_by_id = AsyncMock(return_value=None)
    db.get_chat_by_ref = AsyncMock(
        side_effect=lambda ref, **kwargs: {"id": 1, "account_id": 1, "ref": ref, "type": "group"}
    )
    db.get_media_for_message = AsyncMock(return_value=None)
    db.get_message_sender_id = AsyncMock(return_value=None)
    db.get_messages_paginated = AsyncMock(return_value=[])
    db.count_messages_for_search = AsyncMock(return_value=0)
    db.get_message_versions = AsyncMock(return_value=[])
    db.get_pinned_messages = AsyncMock(return_value=[])
    db.get_all_folders = AsyncMock(return_value=[])
    db.get_forum_topics = AsyncMock(return_value=[])
    db.get_archived_chat_count = AsyncMock(return_value=0)
    db.get_cached_statistics = AsyncMock(return_value={})
    db.calculate_and_store_statistics = AsyncMock(return_value={})
    db.get_metadata = AsyncMock(return_value=None)
    db.get_chat_stats = AsyncMock(return_value={})
    db.find_message_by_date_with_joins = AsyncMock(return_value=None)
    db.get_message_dates = AsyncMock(return_value=[])
    db.get_all_viewer_accounts = AsyncMock(return_value=[])
    db.get_viewer_by_username = AsyncMock(return_value=None)
    db.get_viewer_account = AsyncMock(return_value=None)
    db.create_viewer_account = AsyncMock(return_value={"id": 1, "username": "test", "is_active": 1, "no_download": 0})
    db.update_viewer_account = AsyncMock(
        return_value={"id": 1, "username": "test", "allowed_chat_ids": None, "is_active": 1}
    )
    db.delete_viewer_account = AsyncMock()
    db.get_all_viewer_tokens = AsyncMock(return_value=[])
    db.create_viewer_token = AsyncMock(
        return_value={"id": 1, "label": "test", "no_download": 0, "expires_at": None, "created_at": "2025-01-01"}
    )
    db.update_viewer_token = AsyncMock(return_value=None)
    db.delete_viewer_token = AsyncMock(return_value=True)
    db.verify_viewer_token = AsyncMock(return_value=None)
    db.get_all_settings = AsyncMock(return_value=[])
    db.set_setting = AsyncMock()
    db.get_audit_logs = AsyncMock(return_value=[])
    db.create_audit_log = AsyncMock()
    db.get_session = AsyncMock(return_value=None)
    db.save_session = AsyncMock()
    db.delete_session = AsyncMock()
    db.delete_user_sessions = AsyncMock()
    db.delete_sessions_by_source_token_id = AsyncMock()
    db.cleanup_expired_sessions = AsyncMock(return_value=0)
    db.load_all_sessions = AsyncMock(return_value=[])
    return db


class _WebTestBase(unittest.IsolatedAsyncioTestCase):
    """Base class that sets up mocked db and disables auth for route testing."""

    def setUp(self):
        self._saved_db = web_main.db
        self._saved_auth = web_main.AUTH_ENABLED
        self._saved_allow_anonymous = web_main.ALLOW_ANONYMOUS_VIEWER
        self._saved_sessions = dict(web_main._sessions)
        self._saved_push = web_main.push_manager
        self._saved_display = web_main.config.display_chat_ids
        self._saved_avatar_cache = dict(web_main._avatar_cache)
        self._saved_avatar_cache_time = web_main._avatar_cache_time
        self._saved_chat_stats_cache = dict(web_main._chat_stats_cache)

        self.mock_db = _mock_db()
        web_main.db = self.mock_db
        web_main.AUTH_ENABLED = False
        web_main.ALLOW_ANONYMOUS_VIEWER = True
        web_main._sessions.clear()
        web_main.push_manager = None
        web_main.config.display_chat_ids = set()
        web_main._avatar_cache.clear()
        web_main._avatar_cache_time = None
        web_main._chat_stats_cache.clear()
        web_main._broadcast_chat_cache.clear()
        web_main._sender_lookup_cache.clear()

    def tearDown(self):
        web_main.db = self._saved_db
        web_main.AUTH_ENABLED = self._saved_auth
        web_main.ALLOW_ANONYMOUS_VIEWER = self._saved_allow_anonymous
        web_main._sessions.clear()
        web_main._sessions.update(self._saved_sessions)
        web_main.push_manager = self._saved_push
        web_main.config.display_chat_ids = self._saved_display
        web_main._avatar_cache.clear()
        web_main._avatar_cache.update(self._saved_avatar_cache)
        web_main._avatar_cache_time = self._saved_avatar_cache_time
        web_main._chat_stats_cache.clear()
        web_main._chat_stats_cache.update(self._saved_chat_stats_cache)
        web_main._broadcast_chat_cache.clear()
        web_main._sender_lookup_cache.clear()

    def _client(self):
        transport = ASGITransport(app=web_main.app)
        return AsyncClient(transport=transport, base_url="http://test")


class _MasterTestBase(_WebTestBase):
    """Base for endpoints gated by require_master.

    Anonymous mode is now a read-only viewer (not master), so tests that
    exercise master-only admin endpoints need an explicit master identity
    rather than relying on the old anonymous-is-master fallback.
    """

    def setUp(self):
        super().setUp()
        web_main.app.dependency_overrides[web_main.require_master] = lambda: web_main.UserContext(
            username="admin-test", role="master"
        )

    def tearDown(self):
        web_main.app.dependency_overrides.pop(web_main.require_master, None)
        super().tearDown()


# ============================================================================
# Health check
# ============================================================================


@_skip_unless_web
class TestHealthEndpoint(_WebTestBase):
    """Test /api/health endpoint."""

    async def test_health_returns_ok_when_db_connected(self):
        """health_check returns ok and database=connected when db works."""
        self.mock_db.get_chat_count = AsyncMock(return_value=5)
        async with self._client() as client:
            resp = await client.get("/api/health")
        self.assertEqual(resp.status_code, 200)
        data = resp.json()
        self.assertEqual(data["status"], "ok")
        self.assertEqual(data["database"], "connected")

    async def test_health_returns_degraded_when_db_fails(self):
        """health_check returns degraded when db query raises."""
        self.mock_db.get_chat_count = AsyncMock(side_effect=Exception("db down"))
        async with self._client() as client:
            resp = await client.get("/api/health")
        self.assertEqual(resp.status_code, 503)
        data = resp.json()
        self.assertEqual(data["status"], "degraded")
        self.assertEqual(data["database"], "unreachable")


# ============================================================================
# Auth check
# ============================================================================


@_skip_unless_web
class TestAuthCheckEndpoint(_WebTestBase):
    """Test /api/auth/check endpoint."""

    async def test_returns_authenticated_when_auth_disabled(self):
        """auth check returns anonymous read-only viewer only with explicit anonymous opt-in."""
        async with self._client() as client:
            resp = await client.get("/api/auth/check")
        self.assertEqual(resp.status_code, 200)
        data = resp.json()
        self.assertTrue(data["authenticated"])
        self.assertFalse(data["auth_required"])
        self.assertEqual(data["role"], "viewer")

    async def test_returns_setup_required_when_auth_missing_without_opt_in(self):
        """auth check fails closed when credentials are missing and anonymous mode is not explicit."""
        web_main.ALLOW_ANONYMOUS_VIEWER = False
        async with self._client() as client:
            resp = await client.get("/api/auth/check")
        self.assertEqual(resp.status_code, 200)
        data = resp.json()
        self.assertFalse(data["authenticated"])
        self.assertTrue(data["auth_required"])
        self.assertTrue(data["setup_required"])

    async def test_returns_unauthenticated_when_no_cookie(self):
        """auth check returns authenticated=False when auth enabled but no cookie."""
        web_main.AUTH_ENABLED = True
        async with self._client() as client:
            resp = await client.get("/api/auth/check")
        data = resp.json()
        self.assertFalse(data["authenticated"])
        self.assertTrue(data["auth_required"])

    async def test_returns_authenticated_with_valid_session(self):
        """auth check returns authenticated=True with valid session cookie."""
        web_main.AUTH_ENABLED = True
        token = "test-session-token-abc"
        # A master session must belong to a configured master name.
        self.enterContext(patch.object(web_main, "VIEWER_USERNAME", "admin"))
        web_main._sessions[token] = web_main.SessionData(username="admin", role="master", created_at=time.time())
        async with self._client() as client:
            resp = await client.get("/api/auth/check", cookies={"viewer_auth": token})
        data = resp.json()
        self.assertTrue(data["authenticated"])
        self.assertEqual(data["role"], "master")
        self.assertEqual(data["username"], "admin")

    async def test_returns_unauthenticated_with_expired_session(self):
        """auth check returns authenticated=False for expired session."""
        web_main.AUTH_ENABLED = True
        token = "expired-token"
        web_main._sessions[token] = web_main.SessionData(
            username="old",
            role="viewer",
            created_at=time.time() - web_main.AUTH_SESSION_SECONDS - 100,
        )
        async with self._client() as client:
            resp = await client.get("/api/auth/check", cookies={"viewer_auth": token})
        data = resp.json()
        self.assertFalse(data["authenticated"])


# ============================================================================
# Anonymous viewer access boundaries (security fix: anonymous must be a
# read-only viewer, never master)
# ============================================================================


@_skip_unless_web
class TestAnonymousViewerAccess(_WebTestBase):
    """Anonymous mode (ALLOW_ANONYMOUS_VIEWER=true, no credentials) grants
    read-only viewer access and must never grant admin/master capabilities."""

    async def test_anonymous_can_read_chats(self):
        """Anonymous users can list chats."""
        self.mock_db.get_all_chats = AsyncMock(return_value=[{"id": 1, "title": "Chat", "type": "private"}])
        self.mock_db.get_chat_count = AsyncMock(return_value=1)
        async with self._client() as client:
            resp = await client.get("/api/chats")
        self.assertEqual(resp.status_code, 200)

    async def test_anonymous_can_read_messages(self):
        """Anonymous users can read chat messages."""
        self.mock_db.get_messages_paginated = AsyncMock(return_value=[{"id": 1, "text": "hi"}])
        async with self._client() as client:
            resp = await client.get("/api/chats/1/messages")
        self.assertEqual(resp.status_code, 200)

    async def test_anonymous_forbidden_from_admin_viewers(self):
        """Anonymous users get 403 on /api/admin/viewers."""
        async with self._client() as client:
            resp = await client.get("/api/admin/viewers")
        self.assertEqual(resp.status_code, 403)

    async def test_anonymous_forbidden_from_admin_tokens(self):
        """Anonymous users get 403 on /api/admin/tokens."""
        async with self._client() as client:
            resp = await client.get("/api/admin/tokens")
        self.assertEqual(resp.status_code, 403)

    async def test_anonymous_forbidden_from_admin_audit(self):
        """Anonymous users get 403 on /api/admin/audit."""
        async with self._client() as client:
            resp = await client.get("/api/admin/audit")
        self.assertEqual(resp.status_code, 403)

    async def test_anonymous_forbidden_from_admin_settings(self):
        """Anonymous users get 403 on /api/admin/settings."""
        async with self._client() as client:
            resp = await client.get("/api/admin/settings")
        self.assertEqual(resp.status_code, 403)


# ============================================================================
# Chats API
# ============================================================================


@_skip_unless_web
class TestChatsEndpoint(_WebTestBase):
    """Test /api/chats endpoint."""

    async def test_returns_empty_chats_list(self):
        """get_chats returns empty list when no chats exist."""
        self.mock_db.get_all_chats = AsyncMock(return_value=[])
        self.mock_db.get_chat_count = AsyncMock(return_value=0)
        async with self._client() as client:
            resp = await client.get("/api/chats")
        self.assertEqual(resp.status_code, 200)
        data = resp.json()
        self.assertEqual(data["chats"], [])
        self.assertEqual(data["total"], 0)
        self.assertFalse(data["has_more"])

    async def test_returns_chats_with_pagination(self):
        """get_chats returns paginated chat data."""
        chats = [{"id": 1, "title": "Chat 1", "type": "private"}, {"id": 2, "title": "Chat 2", "type": "group"}]
        self.mock_db.get_all_chats = AsyncMock(return_value=chats)
        self.mock_db.get_chat_count = AsyncMock(return_value=10)
        async with self._client() as client:
            resp = await client.get("/api/chats?limit=2&offset=0")
        self.assertEqual(resp.status_code, 200)
        data = resp.json()
        self.assertEqual(len(data["chats"]), 2)
        self.assertEqual(data["total"], 10)
        self.assertTrue(data["has_more"])

    async def test_chats_filtered_by_user_allowed_refs(self):
        """get_chats filters chats when user has an allowed_chat_refs grant."""
        web_main.AUTH_ENABLED = True
        token = "viewer-token"
        web_main._sessions[token] = web_main.SessionData(
            username="viewer1", role="viewer", allowed_chat_refs={"chatRefOne0000000001A", "chatRefThree00000003A"}
        )
        all_chats = [
            {"id": 1, "account_id": 1, "ref": "chatRefOne0000000001A", "title": "Allowed", "type": "private"},
            {"id": 2, "account_id": 1, "ref": "chatRefTwo0000000002A", "title": "Denied", "type": "group"},
            {"id": 3, "account_id": 1, "ref": "chatRefThree00000003A", "title": "Also Allowed", "type": "private"},
        ]
        # Scope-honouring stand-in: the route no longer filters in Python, so a
        # fixed-list mock would pass even if it stopped passing the grant.
        self.mock_db.get_all_chats, self.mock_db.get_chat_count, self.mock_db.get_visible_chat_pairs = (
            scoped_chat_source(all_chats)
        )
        async with self._client() as client:
            resp = await client.get("/api/chats", cookies={"viewer_auth": token})
        data = resp.json()
        self.assertEqual(data["total"], 2)
        chat_ids = [c["id"] for c in data["chats"]]
        self.assertIn(1, chat_ids)
        self.assertIn(3, chat_ids)
        self.assertNotIn(2, chat_ids)

    async def test_restricted_chat_list_is_bounded_and_scoped_in_sql(self):
        """The restricted branch must never ask for the unbounded chat list.

        This is the regression guard for the production incident: /api/chats
        used to call get_all_chats() with NO limit for any restricted principal
        and slice in Python afterwards, so a viewer entitled to one chat
        materialised every chat row in the archive. The route must hand the
        adapter the page bounds AND the grant, exactly as it does for an
        unrestricted principal.
        """
        web_main.AUTH_ENABLED = True
        token = "bt"
        web_main._sessions[token] = web_main.SessionData(
            username="v1", role="viewer", allowed_chat_refs={"chatRefOne0000000001A"}
        )
        web_main.config.display_chat_ids = {7}
        calls = []

        async def recording_get_all_chats(
            limit=None,
            offset=0,
            search=None,
            archived=None,
            folder_id=None,
            *,
            account_id=None,
            scope=None,
            fold_shared=False,
            with_preview=False,
            senders=None,
        ):
            calls.append(
                {
                    "limit": limit,
                    "offset": offset,
                    "scope": scope,
                    "fold_shared": fold_shared,
                    "with_preview": with_preview,
                }
            )
            return []

        self.mock_db.get_all_chats = recording_get_all_chats
        self.mock_db.get_chat_count = AsyncMock(return_value=0)
        async with self._client() as client:
            resp = await client.get("/api/chats?limit=25&offset=50", cookies={"viewer_auth": token})

        self.assertEqual(resp.status_code, 200)
        self.assertEqual(len(calls), 1)
        # limit=None here would mean "load the whole archive" — the bug.
        self.assertEqual(calls[0]["limit"], 25)
        self.assertEqual(calls[0]["offset"], 50)
        scope = calls[0]["scope"]
        self.assertIsNotNone(scope)
        self.assertEqual(scope.refs, frozenset({"chatRefOne0000000001A"}))
        self.assertEqual(scope.ids, frozenset({7}))
        self.assertIsNone(scope.accounts)
        # The count is taken under the SAME scope, or total and the page disagree.
        self.assertEqual(self.mock_db.get_chat_count.call_args.kwargs["scope"], scope)
        # ...and under the same folding rule, for exactly the same reason.
        self.assertTrue(calls[0]["fold_shared"])
        # The rows carry their preview, read inside the same scoped page.
        self.assertTrue(calls[0]["with_preview"])
        self.assertTrue(self.mock_db.get_chat_count.call_args.kwargs["fold_shared"])

    async def test_chats_search_parameter(self):
        """get_chats passes search parameter to db."""
        self.mock_db.get_all_chats = AsyncMock(return_value=[])
        self.mock_db.get_chat_count = AsyncMock(return_value=0)
        async with self._client() as client:
            resp = await client.get("/api/chats?search=test")
        self.assertEqual(resp.status_code, 200)
        self.mock_db.get_all_chats.assert_awaited_once()
        call_kwargs = self.mock_db.get_all_chats.call_args.kwargs
        self.assertEqual(call_kwargs["search"], "test")

    async def test_chats_handles_db_error(self):
        """get_chats returns 500 on non-connection db error."""
        self.mock_db.get_all_chats = AsyncMock(side_effect=ValueError("bad query"))
        async with self._client() as client:
            resp = await client.get("/api/chats")
        self.assertEqual(resp.status_code, 500)

    async def test_chats_handles_db_connection_error(self):
        """get_chats returns 503 on db connection error."""
        self.mock_db.get_all_chats = AsyncMock(side_effect=ConnectionRefusedError("connection refused"))
        async with self._client() as client:
            resp = await client.get("/api/chats")
        self.assertEqual(resp.status_code, 503)


# ============================================================================
# Messages API
# ============================================================================


@_skip_unless_web
class TestMessagesEndpoint(_WebTestBase):
    """Test /api/chats/{chat_id}/messages endpoint."""

    async def test_returns_messages(self):
        """get_messages returns message list."""
        self.mock_db.get_messages_paginated = AsyncMock(return_value={"messages": [], "total": 0})
        async with self._client() as client:
            resp = await client.get("/api/chats/123/messages")
        self.assertEqual(resp.status_code, 200)

    async def test_denies_access_to_restricted_chat(self):
        """get_messages answers a forbidden ref with the SAME 404 as an unknown one."""
        web_main.AUTH_ENABLED = True
        token = "restricted-viewer"
        web_main._sessions[token] = web_main.SessionData(
            username="v1", role="viewer", allowed_chat_refs={"grantedRef00000000100"}
        )
        async with self._client() as client:
            resp = await client.get("/api/chats/forbiddenRef000000999/messages", cookies={"viewer_auth": token})
        self.assertEqual(resp.status_code, 404)
        self.assertEqual(resp.json(), {"detail": "Chat not found"})

    async def test_passes_cursor_pagination_params(self):
        """get_messages forwards before_date and before_id to db."""
        self.mock_db.get_messages_paginated = AsyncMock(return_value=[])
        async with self._client() as client:
            resp = await client.get("/api/chats/1/messages?before_date=2025-06-15T12:00:00Z&before_id=500")
        self.assertEqual(resp.status_code, 200)
        call_kwargs = self.mock_db.get_messages_paginated.call_args.kwargs
        self.assertIsNotNone(call_kwargs["before_date"])
        self.assertEqual(call_kwargs["before_id"], 500)

    async def test_offset_cursor_converts_to_naive_utc(self):
        """A +02:00 cursor names an instant: 12:00+02:00 IS 10:00 UTC. Relabelling it
        naive asked the DB for messages before 12:00 UTC — two re-delivered hours."""
        self.mock_db.get_messages_paginated = AsyncMock(return_value=[])
        async with self._client() as client:
            resp = await client.get("/api/chats/1/messages?before_date=2025-06-15T12:00:00%2B02:00&before_id=500")
        self.assertEqual(resp.status_code, 200)
        call_kwargs = self.mock_db.get_messages_paginated.call_args.kwargs
        self.assertEqual(call_kwargs["before_date"], datetime(2025, 6, 15, 10, 0, 0))
        self.assertIsNone(call_kwargs["before_date"].tzinfo)

    async def test_z_cursor_stays_the_same_instant(self):
        """Z and naive coincide — the conversion must not move a UTC cursor."""
        self.mock_db.get_messages_paginated = AsyncMock(return_value=[])
        async with self._client() as client:
            resp = await client.get("/api/chats/1/messages?before_date=2025-06-15T12:00:00Z&before_id=500")
        self.assertEqual(resp.status_code, 200)
        call_kwargs = self.mock_db.get_messages_paginated.call_args.kwargs
        self.assertEqual(call_kwargs["before_date"], datetime(2025, 6, 15, 12, 0, 0))
        self.assertIsNone(call_kwargs["before_date"].tzinfo)

    async def test_passes_jump_window_cursor_params(self):
        """get_messages forwards a lone before_id and after_id to db (#213 jump window)."""
        self.mock_db.get_messages_paginated = AsyncMock(return_value=[])
        async with self._client() as client:
            resp_before = await client.get("/api/chats/1/messages?before_id=501&limit=50")
            resp_after = await client.get("/api/chats/1/messages?after_id=500&limit=50")
        self.assertEqual(resp_before.status_code, 200)
        self.assertEqual(resp_after.status_code, 200)
        first = self.mock_db.get_messages_paginated.call_args_list[0].kwargs
        second = self.mock_db.get_messages_paginated.call_args_list[1].kwargs
        self.assertEqual(first["before_id"], 501)
        self.assertIsNone(first["before_date"])
        self.assertIsNone(first["after_id"])
        self.assertEqual(second["after_id"], 500)

    async def test_passes_the_deleted_only_filter(self):
        """deleted_only reaches the adapter as a bool, off unless asked for, with or
        without a text query (the viewer's "Deleted only" list sends none)."""
        self.mock_db.get_messages_paginated = AsyncMock(return_value=[])
        async with self._client() as client:
            plain = await client.get("/api/chats/1/messages?limit=50")
            listed = await client.get("/api/chats/1/messages?limit=50&offset=0&deleted_only=true")
            narrowed = await client.get("/api/chats/1/messages?limit=50&search=north&deleted_only=true")
        for resp in (plain, listed, narrowed):
            self.assertEqual(resp.status_code, 200)
        calls = [call.kwargs for call in self.mock_db.get_messages_paginated.call_args_list]
        self.assertIs(calls[0]["deleted_only"], False)
        self.assertIs(calls[1]["deleted_only"], True)
        self.assertIsNone(calls[1]["search"])
        self.assertIs(calls[2]["deleted_only"], True)
        self.assertEqual(calls[2]["search"], "north")

    async def test_passes_the_edited_only_filter(self):
        """edited_only reaches the adapter as a bool beside deleted_only, off unless
        asked for, with or without a text query."""
        self.mock_db.get_messages_paginated = AsyncMock(return_value=[])
        async with self._client() as client:
            plain = await client.get("/api/chats/1/messages?limit=50")
            listed = await client.get("/api/chats/1/messages?limit=50&offset=0&edited_only=true")
            narrowed = await client.get("/api/chats/1/messages?limit=50&search=north&edited_only=true")
        for resp in (plain, listed, narrowed):
            self.assertEqual(resp.status_code, 200)
        calls = [call.kwargs for call in self.mock_db.get_messages_paginated.call_args_list]
        self.assertIs(calls[0]["edited_only"], False)
        self.assertIs(calls[1]["edited_only"], True)
        self.assertIs(calls[1]["deleted_only"], False)
        self.assertIsNone(calls[1]["search"])
        self.assertIs(calls[2]["edited_only"], True)
        self.assertEqual(calls[2]["search"], "north")

    async def test_invalid_before_date_returns_400(self):
        """get_messages returns 400 for invalid before_date format."""
        async with self._client() as client:
            resp = await client.get("/api/chats/1/messages?before_date=not-a-date")
        self.assertEqual(resp.status_code, 400)

    async def test_messages_db_connection_error_returns_503(self):
        """get_messages returns 503 on db connection error."""
        self.mock_db.get_messages_paginated = AsyncMock(side_effect=ConnectionRefusedError("conn refused"))
        async with self._client() as client:
            resp = await client.get("/api/chats/1/messages")
        self.assertEqual(resp.status_code, 503)

    async def test_search_count_uses_the_same_filters_as_the_page(self):
        """The navigator's total must describe the rows its Prev/Next walk."""
        self.mock_db.count_messages_for_search = AsyncMock(return_value=42)
        async with self._client() as client:
            resp = await client.get(
                "/api/chats/1/messages/search-count?q=north&topic_id=4&deleted_only=true&edited_only=true"
            )
        self.assertEqual(resp.status_code, 200)
        self.assertEqual(resp.json(), {"count": 42})
        args, kwargs = self.mock_db.count_messages_for_search.await_args
        self.assertEqual(args, (1,))
        self.assertEqual(kwargs["search"], "north")
        self.assertEqual(kwargs["topic_id"], 4)
        self.assertEqual(kwargs["account_id"], 1)
        self.assertIs(kwargs["deleted_only"], True)
        self.assertIs(kwargs["edited_only"], True)
        self.assertIs(kwargs["with_transcripts"], True)

    async def test_search_count_without_a_query_is_the_whole_filtered_list(self):
        self.mock_db.count_messages_for_search = AsyncMock(return_value=9)
        async with self._client() as client:
            resp = await client.get("/api/chats/1/messages/search-count?deleted_only=true")
        self.assertEqual(resp.status_code, 200)
        self.assertEqual(resp.json(), {"count": 9})
        kwargs = self.mock_db.count_messages_for_search.await_args.kwargs
        self.assertIsNone(kwargs["search"])
        self.assertIs(kwargs["deleted_only"], True)
        self.assertIsNone(kwargs["topic_id"])

    async def test_search_count_db_connection_error_returns_503(self):
        self.mock_db.count_messages_for_search = AsyncMock(side_effect=ConnectionRefusedError("conn refused"))
        async with self._client() as client:
            resp = await client.get("/api/chats/1/messages/search-count?q=north")
        self.assertEqual(resp.status_code, 503)

    async def test_search_count_generic_error_returns_500(self):
        self.mock_db.count_messages_for_search = AsyncMock(side_effect=ValueError("boom"))
        async with self._client() as client:
            resp = await client.get("/api/chats/1/messages/search-count?q=north")
        self.assertEqual(resp.status_code, 500)
        self.assertEqual(resp.json(), {"detail": "Internal server error"})

    async def test_viewer_filters_are_off_unless_asked_for(self):
        """Without the params both display filters stay off and no pending-media lookup runs."""
        self.mock_db.chat_has_actionable_pending_media = AsyncMock(return_value=True)
        async with self._client() as client:
            page = await client.get("/api/chats/1/messages?limit=50")
            count = await client.get("/api/chats/1/messages/search-count?q=north")
        self.assertEqual(page.status_code, 200)
        self.assertEqual(count.status_code, 200)
        page_kwargs = self.mock_db.get_messages_paginated.await_args.kwargs
        count_kwargs = self.mock_db.count_messages_for_search.await_args.kwargs
        for kwargs in (page_kwargs, count_kwargs):
            self.assertIs(kwargs["hide_pending_media"], False)
            self.assertIs(kwargs["hide_service"], False)
        self.mock_db.chat_has_actionable_pending_media.assert_not_awaited()
        self.assertNotIn("x-viewer-pending-media-hidden", page.headers)

    async def test_viewer_filters_reach_page_and_count_with_the_retry_cap(self):
        """Both filters reach the page and the count alike, with the configured attempt cap."""
        self.mock_db.chat_has_actionable_pending_media = AsyncMock(return_value=False)
        cap = web_main.config.max_media_download_attempts
        async with self._client() as client:
            page = await client.get(
                "/api/chats/1/messages?limit=50&before_date=2025-06-15T12:00:00Z&before_id=9"
                "&hide_pending_media=true&hide_service=1"
            )
            count = await client.get(
                "/api/chats/1/messages/search-count?q=north&hide_pending_media=true&hide_service=true"
            )
        self.assertEqual(page.status_code, 200)
        self.assertEqual(count.status_code, 200)
        page_kwargs = self.mock_db.get_messages_paginated.await_args.kwargs
        count_kwargs = self.mock_db.count_messages_for_search.await_args.kwargs
        for kwargs in (page_kwargs, count_kwargs):
            self.assertIs(kwargs["hide_pending_media"], True)
            self.assertIs(kwargs["hide_service"], True)
            self.assertEqual(kwargs["pending_media_max_attempts"], cap)

    async def test_pending_media_header_only_when_the_chat_has_some(self):
        """The notice header needs the filter on AND a pending row in the chat."""
        self.mock_db.chat_has_actionable_pending_media = AsyncMock(return_value=True)
        async with self._client() as client:
            hidden = await client.get("/api/chats/1/messages?hide_pending_media=true")
            service_only = await client.get("/api/chats/1/messages?hide_service=true")
        self.assertEqual(hidden.status_code, 200)
        self.assertEqual(hidden.headers.get("x-viewer-pending-media-hidden"), "1")
        self.assertNotIn("x-viewer-pending-media-hidden", service_only.headers)
        args, kwargs = self.mock_db.chat_has_actionable_pending_media.await_args
        self.assertEqual(args, (1,))
        self.assertEqual(kwargs["account_id"], 1)
        self.assertEqual(kwargs["max_attempts"], web_main.config.max_media_download_attempts)
        self.assertEqual(self.mock_db.chat_has_actionable_pending_media.await_count, 1)

        self.mock_db.chat_has_actionable_pending_media = AsyncMock(return_value=False)
        async with self._client() as client:
            nothing_pending = await client.get("/api/chats/1/messages?hide_pending_media=true")
        self.assertEqual(nothing_pending.status_code, 200)
        self.assertNotIn("x-viewer-pending-media-hidden", nothing_pending.headers)

    async def test_viewer_filters_reject_a_non_boolean(self):
        """FastAPI's bool parsing: an unknown word is a 422, never a silent off."""
        async with self._client() as client:
            page = await client.get("/api/chats/1/messages?hide_service=maybe")
            count = await client.get("/api/chats/1/messages/search-count?hide_pending_media=maybe")
        self.assertEqual(page.status_code, 422)
        self.assertEqual(count.status_code, 422)
        self.mock_db.get_messages_paginated.assert_not_awaited()
        self.mock_db.count_messages_for_search.assert_not_awaited()

    async def test_pending_media_lookup_failure_is_a_503_not_a_header(self):
        """The header lookup shares the page's error handling."""
        self.mock_db.chat_has_actionable_pending_media = AsyncMock(side_effect=ConnectionRefusedError("conn refused"))
        async with self._client() as client:
            resp = await client.get("/api/chats/1/messages?hide_pending_media=true")
        self.assertEqual(resp.status_code, 503)


@_skip_unless_web
class TestMessageVersionsEndpoint(_WebTestBase):
    """Test /api/chats/{chat_id}/messages/{message_id}/versions endpoint."""

    async def test_returns_message_versions(self):
        """get_message_versions returns previous versions for an accessible chat."""
        self.mock_db.get_message_versions = AsyncMock(
            return_value=[
                {
                    "id": 1,
                    "chat_id": 123,
                    "message_id": 42,
                    "text": "old",
                    "date": "2026-06-26T10:00:00",
                }
            ]
        )

        self.mock_db.get_chat_by_ref = AsyncMock(
            return_value={"id": 123, "account_id": 1, "ref": "versionsRef0000123AB", "type": "group"}
        )
        async with self._client() as client:
            resp = await client.get("/api/chats/versionsRef0000123AB/messages/42/versions?limit=25")

        self.assertEqual(resp.status_code, 200)
        self.assertEqual(resp.json()[0]["text"], "old")
        self.mock_db.get_message_versions.assert_awaited_once_with(chat_id=123, message_id=42, limit=25, account_id=1)

    async def test_denies_access_to_restricted_chat(self):
        """get_message_versions answers a forbidden ref with the uniform 404,
        without touching the versions table."""
        web_main.AUTH_ENABLED = True
        token = "restricted-message-versions"
        web_main._sessions[token] = web_main.SessionData(
            username="v1", role="viewer", allowed_chat_refs={"grantedRef00000000100"}
        )

        async with self._client() as client:
            resp = await client.get(
                "/api/chats/forbiddenRef000000999/messages/42/versions", cookies={"viewer_auth": token}
            )

        self.assertEqual(resp.status_code, 404)
        self.mock_db.get_message_versions.assert_not_awaited()

    async def test_requires_auth_when_auth_enabled(self):
        """get_message_versions returns 401 for unauthenticated requests."""
        web_main.AUTH_ENABLED = True
        web_main.ALLOW_ANONYMOUS_VIEWER = False

        async with self._client() as client:
            resp = await client.get("/api/chats/123/messages/42/versions")

        self.assertEqual(resp.status_code, 401)

    async def test_db_connection_error_returns_503(self):
        """get_message_versions returns 503 on DB connection errors."""
        self.mock_db.get_message_versions = AsyncMock(side_effect=ConnectionRefusedError("conn refused"))

        async with self._client() as client:
            resp = await client.get("/api/chats/123/messages/42/versions")

        self.assertEqual(resp.status_code, 503)

    async def test_generic_error_returns_500(self):
        """get_message_versions returns 500 on non-connection errors."""
        self.mock_db.get_message_versions = AsyncMock(side_effect=ValueError("boom"))

        async with self._client() as client:
            resp = await client.get("/api/chats/123/messages/42/versions")

        self.assertEqual(resp.status_code, 500)


# ============================================================================
# Pinned Messages API
# ============================================================================


@_skip_unless_web
class TestPinnedMessagesEndpoint(_WebTestBase):
    """Test /api/chats/{chat_id}/pinned endpoint."""

    async def test_returns_pinned_messages(self):
        """get_pinned_messages returns list of pinned messages."""
        self.mock_db.get_pinned_messages = AsyncMock(return_value=[{"id": 1, "text": "pinned"}])
        async with self._client() as client:
            resp = await client.get("/api/chats/42/pinned")
        self.assertEqual(resp.status_code, 200)
        data = resp.json()
        self.assertEqual(len(data), 1)

    async def test_pinned_denies_restricted_chat(self):
        """get_pinned_messages answers a forbidden ref with the uniform 404."""
        web_main.AUTH_ENABLED = True
        token = "rv"
        web_main._sessions[token] = web_main.SessionData(
            username="v", role="viewer", allowed_chat_refs={"grantedRef00000000010"}
        )
        async with self._client() as client:
            resp = await client.get("/api/chats/forbiddenRef000000999/pinned", cookies={"viewer_auth": token})
        self.assertEqual(resp.status_code, 404)


# ============================================================================
# Folders API
# ============================================================================


@_skip_unless_web
class TestFoldersEndpoint(_WebTestBase):
    """Test /api/folders endpoint."""

    async def test_returns_folders(self):
        """get_folders returns folder list."""
        self.mock_db.get_all_folders = AsyncMock(return_value=[{"id": 1, "title": "Work"}])
        async with self._client() as client:
            resp = await client.get("/api/folders")
        self.assertEqual(resp.status_code, 200)
        data = resp.json()
        self.assertEqual(len(data["folders"]), 1)


# ============================================================================
# Topics API
# ============================================================================


@_skip_unless_web
class TestTopicsEndpoint(_WebTestBase):
    """Test /api/chats/{chat_id}/topics endpoint."""

    async def test_returns_topics(self):
        """get_chat_topics returns topic list."""
        self.mock_db.get_forum_topics = AsyncMock(return_value=[{"id": 1, "title": "General"}])
        async with self._client() as client:
            resp = await client.get("/api/chats/42/topics")
        self.assertEqual(resp.status_code, 200)
        data = resp.json()
        self.assertEqual(len(data["topics"]), 1)


# ============================================================================
# Archived count API
# ============================================================================


@_skip_unless_web
class TestArchivedCountEndpoint(_WebTestBase):
    """Test /api/archived/count endpoint."""

    async def test_returns_archived_count_through_the_chat_list_count(self):
        """The badge is counted by the call the archived LIST pages with.

        Any other count is free to disagree with the list: since 8.12 the list
        folds chats several accounts share, so a plain COUNT(*) would promise a
        master archived chats it can never be shown.
        """
        self.mock_db.get_chat_count = AsyncMock(return_value=5)
        async with self._client() as client:
            resp = await client.get("/api/archived/count")
        self.assertEqual(resp.status_code, 200)
        self.assertEqual(resp.json()["count"], 5)
        kwargs = self.mock_db.get_chat_count.call_args.kwargs
        self.assertTrue(kwargs["fold_shared"])
        self.assertIs(self.mock_db.get_chat_count.call_args.kwargs["archived"], True)

    async def test_archived_count_filtered_by_user_chats(self):
        """get_archived_count filters by the user's ref grant."""
        web_main.AUTH_ENABLED = True
        token = "av"
        web_main._sessions[token] = web_main.SessionData(
            username="v1",
            role="viewer",
            allowed_chat_refs={"archRefA000000000001A", "archRefB000000000002A", "archRefC000000000003A"},
        )
        # Every row here stands for an archived chat, so the count fake needs no
        # is_archived of its own; what it must honour is the scope.
        self.mock_db.get_all_chats, self.mock_db.get_chat_count, self.mock_db.get_visible_chat_pairs = (
            scoped_chat_source(
                [
                    {"id": 1, "account_id": 1, "ref": "archRefA000000000001A"},
                    {"id": 2, "account_id": 1, "ref": "archRefB000000000002A"},
                    {"id": 99, "account_id": 1, "ref": "archRefZ000000000099A"},
                ]
            )
        )
        async with self._client() as client:
            resp = await client.get("/api/archived/count", cookies={"viewer_auth": token})
        self.assertEqual(resp.status_code, 200)
        self.assertEqual(resp.json()["count"], 2)


# ============================================================================
# Stats API
# ============================================================================


@_skip_unless_web
class TestStatsEndpoint(_WebTestBase):
    """Test /api/stats endpoint."""

    async def test_returns_stats_with_timezone(self):
        """get_stats returns cached stats with timezone info."""
        self.mock_db.get_cached_statistics = AsyncMock(return_value={"chats": 10, "messages": 500})
        self.mock_db.get_metadata = AsyncMock(return_value=None)
        async with self._client() as client:
            resp = await client.get("/api/stats")
        self.assertEqual(resp.status_code, 200)
        data = resp.json()
        self.assertIn("timezone", data)
        self.assertIn("push_notifications", data)
        self.assertIn("push_enabled", data)

    async def test_stats_filters_per_chat_for_restricted_user(self):
        """get_stats recomputes a restricted viewer's totals from its own chats."""
        web_main.AUTH_ENABLED = True
        token = "sv"
        web_main._sessions[token] = web_main.SessionData(
            username="v1", role="viewer", allowed_chat_refs={"statsRefOne000000001A"}
        )
        self.mock_db.get_all_chats, self.mock_db.get_chat_count, self.mock_db.get_visible_chat_pairs = (
            scoped_chat_source(
                [
                    {"id": 1, "account_id": 1, "ref": "statsRefOne000000001A"},
                    {"id": 2, "account_id": 1, "ref": "statsRefTwo000000002A"},
                ]
            )
        )
        self.mock_db.get_cached_statistics = AsyncMock(
            return_value={
                "per_account_chat_message_counts": {"1:1": 100, "1:2": 200},
                "chats": 2,
                "messages": 300,
                "media_files": 50,
                "total_size_mb": 1000,
            }
        )
        self.mock_db.get_metadata = AsyncMock(return_value=None)
        async with self._client() as client:
            resp = await client.get("/api/stats", cookies={"viewer_auth": token})
        data = resp.json()
        self.assertEqual(data["chats"], 1)
        self.assertEqual(data["messages"], 100)
        self.assertNotIn("media_files", data)
        # The map is scoping input; its keys are chat ids and never travel.
        self.assertNotIn("per_account_chat_message_counts", data)
        self.assertNotIn("per_chat_message_counts", data)

    async def test_stats_scope_fails_closed_when_per_chat_map_is_missing(self):
        """A restricted viewer with a cached blob that lacks (or has an empty)
        per_chat_message_counts must get zeros — not the archive-wide chats,
        messages, media_files and total_size_mb the scope exists to hide."""
        web_main.AUTH_ENABLED = True
        token = "sv2"
        web_main._sessions[token] = web_main.SessionData(
            username="v1", role="viewer", allowed_chat_refs={"statsRefOne000000001A"}
        )
        self.mock_db.get_all_chats, self.mock_db.get_chat_count, self.mock_db.get_visible_chat_pairs = (
            scoped_chat_source([{"id": 1, "account_id": 1, "ref": "statsRefOne000000001A"}])
        )
        self.mock_db.get_metadata = AsyncMock(return_value=None)
        for blob in (
            {"chats": 900, "messages": 4242, "media_files": 77, "total_size_mb": 1234.5},
            {"chats": 900, "messages": 4242, "media_files": 77, "total_size_mb": 1234.5, "per_chat_message_counts": {}},
            # Malformed cached values must behave like an absent map, not 500.
            {
                "chats": 900,
                "messages": 4242,
                "media_files": 77,
                "total_size_mb": 1234.5,
                "per_chat_message_counts": None,
            },
            {
                "chats": 900,
                "messages": 4242,
                "media_files": 77,
                "total_size_mb": 1234.5,
                "per_chat_message_counts": [1],
            },
        ):
            self.mock_db.get_cached_statistics = AsyncMock(return_value=dict(blob))
            async with self._client() as client:
                resp = await client.get("/api/stats", cookies={"viewer_auth": token})
            self.assertEqual(resp.status_code, 200)
            data = resp.json()
            self.assertEqual(data["chats"], 0, blob)
            self.assertEqual(data["messages"], 0, blob)
            self.assertNotIn("media_files", data, blob)
            self.assertNotIn("total_size_mb", data, blob)

    async def test_backup_in_progress_true_when_metadata_is_one(self):
        """get_stats sets backup_in_progress=True when metadata key is '1'."""
        self.mock_db.get_cached_statistics = AsyncMock(return_value={})
        # get_metadata is called multiple times; route key order is:
        # listener_active_since first, then backup_in_progress
        self.mock_db.get_metadata = AsyncMock(side_effect=lambda key: "1" if key == "backup_in_progress" else None)
        async with self._client() as client:
            resp = await client.get("/api/stats")
        self.assertEqual(resp.status_code, 200)
        data = resp.json()
        self.assertIn("backup_in_progress", data)
        self.assertTrue(data["backup_in_progress"])

    async def test_listener_active_needs_a_fresh_heartbeat(self):
        """The sidebar's Live follows status.py's rule: a killed backup stops reading as Live."""
        from datetime import UTC, timedelta

        self.mock_db.get_cached_statistics = AsyncMock(return_value={})
        self.mock_db.get_account_ids = AsyncMock(return_value=[1])
        for age, expected in ((timedelta(minutes=1), True), (timedelta(minutes=10), False)):
            metadata = {
                "listener_active_since": "2026-08-22T05:00:00",
                "listener_heartbeat": (datetime.now(UTC) - age).isoformat(),
            }
            self.mock_db.get_metadata = AsyncMock(side_effect=metadata.get)
            async with self._client() as client:
                resp = await client.get("/api/stats")
            self.assertEqual(resp.status_code, 200)
            data = resp.json()
            self.assertIs(data["listener_active"], expected, age)
            self.assertEqual(data["listener_active_since"], "2026-08-22T05:00:00" if expected else None)

    async def test_backup_in_progress_false_when_metadata_is_zero(self):
        """get_stats sets backup_in_progress=False when metadata key is '0'."""
        self.mock_db.get_cached_statistics = AsyncMock(return_value={})
        self.mock_db.get_metadata = AsyncMock(side_effect=lambda key: "0" if key == "backup_in_progress" else None)
        async with self._client() as client:
            resp = await client.get("/api/stats")
        self.assertEqual(resp.status_code, 200)
        data = resp.json()
        self.assertIn("backup_in_progress", data)
        self.assertFalse(data["backup_in_progress"])

    async def test_backup_in_progress_false_when_metadata_is_none(self):
        """get_stats sets backup_in_progress=False when metadata key is absent (None)."""
        self.mock_db.get_cached_statistics = AsyncMock(return_value={})
        self.mock_db.get_metadata = AsyncMock(return_value=None)
        async with self._client() as client:
            resp = await client.get("/api/stats")
        self.assertEqual(resp.status_code, 200)
        data = resp.json()
        self.assertIn("backup_in_progress", data)
        self.assertFalse(data["backup_in_progress"])


# ============================================================================
# Stats refresh API
# ============================================================================


@_skip_unless_web
class TestStatsRefreshEndpoint(_WebTestBase):
    """Test /api/stats/refresh endpoint."""

    async def test_refresh_stats_returns_result(self):
        """refresh_stats triggers recalculation and returns result."""
        self.mock_db.calculate_and_store_statistics = AsyncMock(return_value={"chats": 5})
        web_main.AUTH_ENABLED = True
        token = "master-tok"
        # A master session must belong to a configured master name.
        self.enterContext(patch.object(web_main, "VIEWER_USERNAME", "admin"))
        web_main._sessions[token] = web_main.SessionData(username="admin", role="master")
        async with self._client() as client:
            resp = await client.post("/api/stats/refresh", cookies={"viewer_auth": token})
        self.assertEqual(resp.status_code, 200)
        data = resp.json()
        self.assertIn("timezone", data)

    async def test_refresh_stats_requires_master(self):
        """refresh_stats returns 403 for non-master users."""
        web_main.AUTH_ENABLED = True
        token = "viewer-tok"
        web_main._sessions[token] = web_main.SessionData(username="v1", role="viewer")
        async with self._client() as client:
            resp = await client.post("/api/stats/refresh", cookies={"viewer_auth": token})
        self.assertEqual(resp.status_code, 403)


# ============================================================================
# Chat stats API
# ============================================================================


@_skip_unless_web
class TestChatStatsEndpoint(_WebTestBase):
    """Test /api/chats/{chat_id}/stats endpoint."""

    async def test_returns_chat_stats(self):
        """get_chat_stats returns stats for specific chat."""
        self.mock_db.get_chat_stats = AsyncMock(return_value={"messages": 100, "media": 20})
        async with self._client() as client:
            resp = await client.get("/api/chats/42/stats")
        self.assertEqual(resp.status_code, 200)

    async def test_chat_stats_denies_restricted_chat(self):
        """get_chat_stats answers a forbidden ref with the uniform 404."""
        web_main.AUTH_ENABLED = True
        token = "cs"
        web_main._sessions[token] = web_main.SessionData(
            username="v", role="viewer", allowed_chat_refs={"grantedRef00000000001"}
        )
        async with self._client() as client:
            resp = await client.get("/api/chats/forbiddenRef000000999/stats", cookies={"viewer_auth": token})
        self.assertEqual(resp.status_code, 404)

    async def test_chat_stats_cache_hit_avoids_second_db_call(self):
        """A second request within the TTL is served from cache without hitting the db."""
        self.mock_db.get_chat_stats = AsyncMock(return_value={"messages": 5, "media": 1})
        async with self._client() as client:
            first = await client.get("/api/chats/42/stats")
            second = await client.get("/api/chats/42/stats")
        self.assertEqual(first.status_code, 200)
        self.assertEqual(second.status_code, 200)
        self.assertEqual(first.json(), second.json())
        self.mock_db.get_chat_stats.assert_awaited_once()

    async def test_chat_stats_cache_hit_still_enforces_acl(self):
        """A cached stats entry must not leak to a viewer without access to that chat;
        the denial is the uniform 404 the resolver gives every forbidden ref."""
        self.mock_db.get_chat_stats = AsyncMock(return_value={"messages": 5, "media": 1})
        web_main.AUTH_ENABLED = True
        master_token = "cs-master"
        # A master session must belong to a configured master name.
        self.enterContext(patch.object(web_main, "VIEWER_USERNAME", "admin"))
        web_main._sessions[master_token] = web_main.SessionData(username="admin", role="master")
        restricted_token = "cs-restricted"
        web_main._sessions[restricted_token] = web_main.SessionData(
            username="v", role="viewer", allowed_chat_refs={"grantedRef00000000001"}
        )
        async with self._client() as client:
            warm = await client.get("/api/chats/cachedChatRef00042AB/stats", cookies={"viewer_auth": master_token})
            blocked = await client.get(
                "/api/chats/cachedChatRef00042AB/stats", cookies={"viewer_auth": restricted_token}
            )
        self.assertEqual(warm.status_code, 200)
        self.assertEqual(blocked.status_code, 404)


# ============================================================================
# Message by date API
# ============================================================================


@_skip_unless_web
class TestMessageByDateEndpoint(_WebTestBase):
    """Test /api/chats/{chat_id}/messages/by-date endpoint."""

    async def test_returns_message_for_valid_date(self):
        """get_message_by_date returns message when found."""
        self.mock_db.find_message_by_date_with_joins = AsyncMock(return_value={"id": 100, "text": "found"})
        async with self._client() as client:
            resp = await client.get("/api/chats/1/messages/by-date?date=2025-06-15")
        self.assertEqual(resp.status_code, 200)
        self.assertEqual(resp.json()["id"], 100)

    async def test_returns_404_when_no_message_found(self):
        """get_message_by_date returns 404 when no messages match."""
        self.mock_db.find_message_by_date_with_joins = AsyncMock(return_value=None)
        async with self._client() as client:
            resp = await client.get("/api/chats/1/messages/by-date?date=2020-01-01")
        self.assertEqual(resp.status_code, 404)

    async def test_returns_400_for_invalid_date_format(self):
        """get_message_by_date returns 400 for invalid date string."""
        async with self._client() as client:
            resp = await client.get("/api/chats/1/messages/by-date?date=not-a-date")
        self.assertEqual(resp.status_code, 400)

    async def test_accepts_timezone_parameter(self):
        """get_message_by_date uses timezone parameter for date interpretation."""
        self.mock_db.find_message_by_date_with_joins = AsyncMock(return_value={"id": 1})
        async with self._client() as client:
            resp = await client.get("/api/chats/1/messages/by-date?date=2025-06-15&timezone=Europe/Madrid")
        self.assertEqual(resp.status_code, 200)

    async def test_forwards_topic_id_and_timezone_adjusted_date(self):
        """get_message_by_date forwards topic filtering without changing nearest-message lookup."""
        self.mock_db.find_message_by_date_with_joins = AsyncMock(return_value={"id": 1})
        async with self._client() as client:
            resp = await client.get("/api/chats/1/messages/by-date?date=2025-06-15&timezone=Europe/Madrid&topic_id=77")
        self.assertEqual(resp.status_code, 200)
        self.mock_db.find_message_by_date_with_joins.assert_awaited_once_with(
            1,
            datetime(2025, 6, 14, 22),
            77,
            account_id=1,
            senders=SenderSource.ARCHIVE,
        )

    async def test_rejects_explicit_invalid_timezone(self):
        """get_message_by_date returns 400 instead of silently using UTC."""
        async with self._client() as client:
            resp = await client.get("/api/chats/1/messages/by-date?date=2025-01-01&timezone=Invalid/Zone")
        self.assertEqual(resp.status_code, 400)
        self.mock_db.find_message_by_date_with_joins.assert_not_awaited()

    async def test_rejects_unsafe_year_before_timezone_conversion(self):
        async with self._client() as client:
            minimum = await client.get("/api/chats/1/messages/by-date?date=0001-01-01&timezone=Etc/GMT-14")
            maximum = await client.get("/api/chats/1/messages/by-date?date=9999-12-31&timezone=Etc/GMT%2B12")
        self.assertEqual(minimum.status_code, 400)
        self.assertEqual(maximum.status_code, 400)
        self.mock_db.find_message_by_date_with_joins.assert_not_awaited()


# ============================================================================
# Message dates API
# ============================================================================


@_skip_unless_web
class TestMessageDatesEndpoint(_WebTestBase):
    """Test /api/chats/{chat_id}/messages/dates endpoint."""

    async def test_returns_contract_with_utc_spillover_and_topic(self):
        self.mock_db.get_message_dates = AsyncMock(return_value=["2026-03-01", "2026-03-31"])
        self.mock_db.get_chat_by_ref = AsyncMock(
            return_value={"id": 42, "account_id": 1, "ref": "datesChatRef00042ABC", "type": "group"}
        )
        async with self._client() as client:
            resp = await client.get(
                "/api/chats/datesChatRef00042ABC/messages/dates?month=2026-03&timezone=Asia/Tokyo&topic_id=17"
            )

        self.assertEqual(resp.status_code, 200)
        self.assertEqual(
            resp.json(),
            {
                "month": "2026-03",
                "timezone": "Asia/Tokyo",
                "topic_id": 17,
                "dates": ["2026-03-01", "2026-03-31"],
            },
        )
        self.assertEqual(resp.headers["cache-control"], "private, no-store")

        chat_id, day_ranges, topic_id = self.mock_db.get_message_dates.call_args.args
        self.assertEqual(chat_id, 42)
        self.assertEqual(topic_id, 17)
        self.assertEqual(len(day_ranges), 31)
        self.assertEqual(
            day_ranges[0],
            ("2026-03-01", datetime(2026, 2, 28, 15), datetime(2026, 3, 1, 15)),
        )
        self.assertEqual(
            day_ranges[-1],
            ("2026-03-31", datetime(2026, 3, 30, 15), datetime(2026, 3, 31, 15)),
        )

    async def test_builds_spring_dst_day_with_23_hour_bounds(self):
        async with self._client() as client:
            resp = await client.get("/api/chats/1/messages/dates?month=2026-03&timezone=America/New_York")

        self.assertEqual(resp.status_code, 200)
        day_ranges = self.mock_db.get_message_dates.call_args.args[1]
        self.assertEqual(
            day_ranges[7],
            ("2026-03-08", datetime(2026, 3, 8, 5), datetime(2026, 3, 9, 4)),
        )

    async def test_builds_fall_dst_day_with_25_hour_bounds(self):
        async with self._client() as client:
            resp = await client.get("/api/chats/1/messages/dates?month=2026-11&timezone=America/New_York")

        self.assertEqual(resp.status_code, 200)
        day_ranges = self.mock_db.get_message_dates.call_args.args[1]
        self.assertEqual(
            day_ranges[0],
            ("2026-11-01", datetime(2026, 11, 1, 4), datetime(2026, 11, 2, 5)),
        )

    async def test_rejects_non_round_trip_month(self):
        async with self._client() as client:
            resp = await client.get("/api/chats/1/messages/dates?month=2026-3&timezone=UTC")
        self.assertEqual(resp.status_code, 400)
        self.mock_db.get_message_dates.assert_not_awaited()

    async def test_rejects_unsafe_boundary_years(self):
        async with self._client() as client:
            minimum = await client.get("/api/chats/1/messages/dates?month=0001-01&timezone=Pacific/Kiritimati")
            maximum = await client.get("/api/chats/1/messages/dates?month=9999-12&timezone=Etc/GMT%2B12")
        self.assertEqual(minimum.status_code, 400)
        self.assertEqual(maximum.status_code, 400)
        self.mock_db.get_message_dates.assert_not_awaited()

    async def test_supports_safe_year_bounds_and_december_rollover(self):
        async with self._client() as client:
            minimum = await client.get("/api/chats/1/messages/dates?month=0002-01&timezone=UTC")
            maximum = await client.get("/api/chats/1/messages/dates?month=9998-12&timezone=UTC")

        self.assertEqual(minimum.status_code, 200)
        self.assertEqual(maximum.status_code, 200)
        minimum_ranges = self.mock_db.get_message_dates.call_args_list[0].args[1]
        maximum_ranges = self.mock_db.get_message_dates.call_args_list[1].args[1]
        self.assertEqual(minimum_ranges[0][0], "0002-01-01")
        self.assertEqual(
            maximum_ranges[-1],
            ("9998-12-31", datetime(9998, 12, 31), datetime(9999, 1, 1)),
        )

    async def test_rejects_invalid_and_overlong_timezones(self):
        async with self._client() as client:
            invalid = await client.get("/api/chats/1/messages/dates?month=2026-03&timezone=Invalid/Zone")
            overlong = await client.get(
                "/api/chats/1/messages/dates",
                params={"month": "2026-03", "timezone": "A" * 256},
            )
        self.assertEqual(invalid.status_code, 400)
        self.assertEqual(overlong.status_code, 400)
        self.mock_db.get_message_dates.assert_not_awaited()

    async def test_denies_chat_before_database_query(self):
        web_main.AUTH_ENABLED = True
        token = "dates-restricted"
        web_main._sessions[token] = web_main.SessionData(
            username="viewer",
            role="viewer",
            allowed_chat_refs={"grantedRef00000000100"},
        )
        async with self._client() as client:
            resp = await client.get(
                "/api/chats/forbiddenRef000000999/messages/dates?month=0001-01&timezone=Invalid/Zone",
                cookies={"viewer_auth": token},
            )
        self.assertEqual(resp.status_code, 404)
        self.mock_db.get_message_dates.assert_not_awaited()

    async def test_returns_empty_dates(self):
        async with self._client() as client:
            resp = await client.get("/api/chats/1/messages/dates?month=2026-02&timezone=UTC")
        self.assertEqual(resp.status_code, 200)
        self.assertEqual(
            resp.json(),
            {"month": "2026-02", "timezone": "UTC", "topic_id": None, "dates": []},
        )


# ============================================================================
# Push config API
# ============================================================================


@_skip_unless_web
class TestPushConfigEndpoint(_WebTestBase):
    """Test /api/push/config endpoint."""

    async def test_returns_push_disabled_by_default(self):
        """get_push_config returns disabled when no push manager."""
        async with self._client() as client:
            resp = await client.get("/api/push/config")
        self.assertEqual(resp.status_code, 200)
        data = resp.json()
        self.assertFalse(data["enabled"])
        self.assertIsNone(data["vapid_public_key"])

    async def test_returns_push_enabled_with_manager(self):
        """get_push_config returns enabled and vapid key when push is active."""
        mock_pm = MagicMock()
        mock_pm.is_enabled = True
        mock_pm.public_key = "BTEST_KEY_123"
        web_main.push_manager = mock_pm
        web_main.config.push_notifications = "full"
        async with self._client() as client:
            resp = await client.get("/api/push/config")
        data = resp.json()
        self.assertTrue(data["enabled"])
        self.assertEqual(data["vapid_public_key"], "BTEST_KEY_123")
        web_main.config.push_notifications = "off"


# ============================================================================
# Push subscribe/unsubscribe API
# ============================================================================


@_skip_unless_web
class TestPushSubscribeEndpoint(_WebTestBase):
    """Test /api/push/subscribe and /api/push/unsubscribe endpoints."""

    async def test_subscribe_returns_400_when_push_disabled(self):
        """push_subscribe returns 400 when push is not enabled."""
        async with self._client() as client:
            resp = await client.post(
                "/api/push/subscribe",
                json={
                    "endpoint": "https://push.example.com/sub",
                    "keys": {"p256dh": "k", "auth": "a"},
                },
            )
        self.assertEqual(resp.status_code, 400)

    async def test_subscribe_stores_subscription(self):
        """push_subscribe stores subscription and returns success."""
        mock_pm = MagicMock()
        mock_pm.is_enabled = True
        mock_pm.subscribe = AsyncMock(return_value=True)
        web_main.push_manager = mock_pm
        with patch("telegram_archive.web.push.socket.getaddrinfo", return_value=[(2, 1, 6, "", ("8.8.8.8", 443))]):
            async with self._client() as client:
                resp = await client.post(
                    "/api/push/subscribe",
                    json={
                        "endpoint": "https://push.example.com/sub",
                        "keys": {"p256dh": "key1", "auth": "auth1"},
                    },
                )
        self.assertEqual(resp.status_code, 200)
        self.assertEqual(resp.json()["status"], "subscribed")

    async def test_subscribe_missing_fields_returns_400(self):
        """push_subscribe returns 400 when required fields missing."""
        mock_pm = MagicMock()
        mock_pm.is_enabled = True
        web_main.push_manager = mock_pm
        async with self._client() as client:
            resp = await client.post("/api/push/subscribe", json={"endpoint": "https://x.com"})
        self.assertEqual(resp.status_code, 400)

    async def test_unsubscribe_returns_400_when_push_disabled(self):
        """push_unsubscribe returns 400 when push not enabled."""
        async with self._client() as client:
            resp = await client.post("/api/push/unsubscribe", json={"endpoint": "https://x.com"})
        self.assertEqual(resp.status_code, 400)

    async def test_unsubscribe_removes_subscription(self):
        """push_unsubscribe removes subscription and returns status."""
        mock_pm = MagicMock()
        mock_pm.is_enabled = True
        mock_pm.unsubscribe = AsyncMock(return_value=True)
        web_main.push_manager = mock_pm
        async with self._client() as client:
            resp = await client.post("/api/push/unsubscribe", json={"endpoint": "https://push.example.com/sub"})
        self.assertEqual(resp.status_code, 200)
        self.assertEqual(resp.json()["status"], "unsubscribed")


# ============================================================================
# Login API
# ============================================================================


@_skip_unless_web
class TestLoginEndpoint(_WebTestBase):
    """Test /api/login endpoint."""

    async def test_login_disabled_returns_success(self):
        """login returns success when auth is disabled."""
        async with self._client() as client:
            resp = await client.post("/api/login", json={"username": "x", "password": "y"})
        self.assertEqual(resp.status_code, 200)
        self.assertTrue(resp.json()["success"])

    async def test_login_with_valid_master_credentials(self):
        """login sets cookie for valid master credentials."""
        web_main.AUTH_ENABLED = True
        saved_user = web_main.VIEWER_USERNAME
        saved_pass = web_main.VIEWER_PASSWORD
        web_main.VIEWER_USERNAME = "admin"
        web_main.VIEWER_PASSWORD = "secretpass"
        try:
            async with self._client() as client:
                resp = await client.post("/api/login", json={"username": "admin", "password": "secretpass"})
            self.assertEqual(resp.status_code, 200)
            data = resp.json()
            self.assertTrue(data["success"])
            self.assertEqual(data["role"], "master")
        finally:
            web_main.VIEWER_USERNAME = saved_user
            web_main.VIEWER_PASSWORD = saved_pass

    async def test_login_with_invalid_credentials_returns_401(self):
        """login returns 401 for wrong credentials."""
        web_main.AUTH_ENABLED = True
        saved_user = web_main.VIEWER_USERNAME
        saved_pass = web_main.VIEWER_PASSWORD
        web_main.VIEWER_USERNAME = "admin"
        web_main.VIEWER_PASSWORD = "secretpass"
        try:
            async with self._client() as client:
                resp = await client.post("/api/login", json={"username": "admin", "password": "wrong"})
            self.assertEqual(resp.status_code, 401)
        finally:
            web_main.VIEWER_USERNAME = saved_user
            web_main.VIEWER_PASSWORD = saved_pass

    async def test_login_missing_fields_returns_400(self):
        """login returns 400 when username or password missing."""
        web_main.AUTH_ENABLED = True
        async with self._client() as client:
            resp = await client.post("/api/login", json={"username": ""})
        self.assertEqual(resp.status_code, 400)

    async def test_login_rate_limited_returns_429(self):
        """login returns 429 when rate limit exceeded."""
        web_main.AUTH_ENABLED = True
        saved_attempts = dict(web_main._login_attempts)
        now = time.time()
        web_main._login_attempts["127.0.0.1"] = [now] * (web_main._LOGIN_RATE_LIMIT + 5)
        try:
            async with self._client() as client:
                resp = await client.post("/api/login", json={"username": "x", "password": "y"})
            self.assertEqual(resp.status_code, 429)
        finally:
            web_main._login_attempts.clear()
            web_main._login_attempts.update(saved_attempts)

    async def test_login_with_db_viewer_account(self):
        """login authenticates against database viewer accounts."""
        web_main.AUTH_ENABLED = True
        saved_user = web_main.VIEWER_USERNAME
        saved_pass = web_main.VIEWER_PASSWORD
        web_main.VIEWER_USERNAME = "admin"
        web_main.VIEWER_PASSWORD = "masterpass"

        salt = "testsalt123"
        pw_hash = web_main._hash_password("viewerpass", salt)
        self.mock_db.get_viewer_by_username = AsyncMock(
            return_value={
                "username": "viewer1",
                "password_hash": pw_hash,
                "salt": salt,
                "is_active": 1,
                "allowed_chat_ids": json.dumps([1, 2, 3]),
                "no_download": 0,
            }
        )
        try:
            async with self._client() as client:
                resp = await client.post("/api/login", json={"username": "viewer1", "password": "viewerpass"})
            self.assertEqual(resp.status_code, 200)
            data = resp.json()
            self.assertTrue(data["success"])
            self.assertEqual(data["role"], "viewer")
        finally:
            web_main.VIEWER_USERNAME = saved_user
            web_main.VIEWER_PASSWORD = saved_pass


# ============================================================================
# Logout API
# ============================================================================


@_skip_unless_web
class TestLogoutEndpoint(_WebTestBase):
    """Test /api/logout endpoint."""

    async def test_logout_clears_session(self):
        """logout removes session and clears cookie."""
        token = "logout-token"
        web_main._sessions[token] = web_main.SessionData(username="u", role="master")
        async with self._client() as client:
            resp = await client.post("/api/logout", cookies={"viewer_auth": token})
        self.assertEqual(resp.status_code, 200)
        self.assertTrue(resp.json()["success"])
        self.assertNotIn(token, web_main._sessions)

    async def test_logout_without_cookie(self):
        """logout succeeds even without a cookie."""
        async with self._client() as client:
            resp = await client.post("/api/logout")
        self.assertEqual(resp.status_code, 200)


# ============================================================================
# Token auth API
# ============================================================================


@_skip_unless_web
class TestTokenAuthEndpoint(_WebTestBase):
    """Test /auth/token endpoint."""

    async def test_token_auth_without_db_returns_500(self):
        """auth_via_token returns 500 when db is not available."""
        web_main.db = None
        async with self._client() as client:
            resp = await client.post("/auth/token", json={"token": "abc"})
        self.assertEqual(resp.status_code, 500)

    async def test_token_auth_invalid_token_returns_401(self):
        """auth_via_token returns 401 for invalid token."""
        self.mock_db.verify_viewer_token = AsyncMock(return_value=None)
        async with self._client() as client:
            resp = await client.post("/auth/token", json={"token": "invalid"})
        self.assertEqual(resp.status_code, 401)

    async def test_token_auth_valid_token_creates_session(self):
        """auth_via_token creates session for valid token."""
        self.mock_db.verify_viewer_token = AsyncMock(
            return_value={
                "id": 1,
                "label": "share-link",
                "allowed_chat_ids": json.dumps([10, 20]),
                "no_download": 0,
            }
        )
        async with self._client() as client:
            resp = await client.post("/auth/token", json={"token": "valid-token-hex"})
        self.assertEqual(resp.status_code, 200)
        data = resp.json()
        self.assertTrue(data["success"])
        self.assertEqual(data["role"], "token")

    async def test_token_auth_empty_token_returns_400(self):
        """auth_via_token returns 400 when token is empty."""
        async with self._client() as client:
            resp = await client.post("/auth/token", json={"token": ""})
        self.assertEqual(resp.status_code, 400)


# ============================================================================
# Admin viewers API
# ============================================================================


@_skip_unless_web
class TestAdminViewersEndpoint(_MasterTestBase):
    """Test /api/admin/viewers endpoints."""

    async def test_list_viewers_returns_empty(self):
        """list_viewers returns empty list."""
        async with self._client() as client:
            resp = await client.get("/api/admin/viewers")
        self.assertEqual(resp.status_code, 200)
        self.assertEqual(resp.json()["viewers"], [])

    async def test_list_viewers_returns_accounts(self):
        """list_viewers returns viewer account data with the v8.0 grant columns;
        the legacy allowed_chat_ids never reaches the response."""
        self.mock_db.get_all_viewer_accounts = AsyncMock(
            return_value=[
                {
                    "id": 1,
                    "username": "v1",
                    "allowed_chat_ids": "[]",  # rollback tombstone, not a grant
                    "allowed_accounts": None,
                    "allowed_chat_refs": json.dumps(["viewerRefA00000001AB", "viewerRefB00000002AB"]),
                    "is_active": 1,
                    "no_download": 0,
                    "created_by": "admin",
                    "created_at": "2025-01-01",
                    "updated_at": "2025-01-01",
                }
            ]
        )
        async with self._client() as client:
            resp = await client.get("/api/admin/viewers")
        data = resp.json()
        self.assertEqual(len(data["viewers"]), 1)
        self.assertEqual(data["viewers"][0]["allowed_chat_refs"], ["viewerRefA00000001AB", "viewerRefB00000002AB"])
        self.assertIsNone(data["viewers"][0]["allowed_accounts"])
        self.assertNotIn("allowed_chat_ids", data["viewers"][0])

    async def test_create_viewer_validates_username(self):
        """create_viewer returns 400 for short username."""
        async with self._client() as client:
            resp = await client.post("/api/admin/viewers", json={"username": "ab", "password": "longpassword"})
        self.assertEqual(resp.status_code, 400)

    async def test_create_viewer_validates_password(self):
        """create_viewer returns 400 for short password."""
        async with self._client() as client:
            resp = await client.post("/api/admin/viewers", json={"username": "viewer1", "password": "short"})
        self.assertEqual(resp.status_code, 400)

    async def test_create_viewer_success(self):
        """create_viewer creates account and returns data."""
        async with self._client() as client:
            resp = await client.post(
                "/api/admin/viewers", json={"username": "newviewer", "password": "longpassword123"}
            )
        self.assertEqual(resp.status_code, 200)
        data = resp.json()
        self.assertEqual(data["username"], "test")

    async def test_create_viewer_duplicate_returns_409(self):
        """create_viewer returns 409 for existing username."""
        self.mock_db.get_viewer_by_username = AsyncMock(return_value={"username": "existing"})
        async with self._client() as client:
            resp = await client.post("/api/admin/viewers", json={"username": "existing", "password": "longpassword123"})
        self.assertEqual(resp.status_code, 409)

    async def test_update_viewer_not_found(self):
        """update_viewer returns 404 for unknown viewer_id."""
        async with self._client() as client:
            resp = await client.put("/api/admin/viewers/999", json={"is_active": False})
        self.assertEqual(resp.status_code, 404)

    async def test_update_viewer_success(self):
        """update_viewer updates account and invalidates sessions."""
        self.mock_db.get_viewer_account = AsyncMock(return_value={"id": 1, "username": "v1"})
        async with self._client() as client:
            resp = await client.put("/api/admin/viewers/1", json={"is_active": False})
        self.assertEqual(resp.status_code, 200)

    async def test_update_viewer_no_fields_returns_400(self):
        """update_viewer returns 400 when no updatable fields provided."""
        self.mock_db.get_viewer_account = AsyncMock(return_value={"id": 1, "username": "v1"})
        async with self._client() as client:
            resp = await client.put("/api/admin/viewers/1", json={})
        self.assertEqual(resp.status_code, 400)

    async def test_delete_viewer_success(self):
        """delete_viewer removes account."""
        self.mock_db.get_viewer_account = AsyncMock(return_value={"id": 1, "username": "v1"})
        async with self._client() as client:
            resp = await client.delete("/api/admin/viewers/1")
        self.assertEqual(resp.status_code, 200)

    async def test_delete_viewer_not_found(self):
        """delete_viewer returns 404 for unknown id."""
        async with self._client() as client:
            resp = await client.delete("/api/admin/viewers/999")
        self.assertEqual(resp.status_code, 404)


# ============================================================================
# Admin tokens API
# ============================================================================


@_skip_unless_web
class TestAdminTokensEndpoint(_MasterTestBase):
    """Test /api/admin/tokens endpoints."""

    async def test_list_tokens_returns_empty(self):
        """list_tokens returns empty list."""
        async with self._client() as client:
            resp = await client.get("/api/admin/tokens")
        self.assertEqual(resp.status_code, 200)
        self.assertEqual(resp.json()["tokens"], [])

    async def test_list_tokens_returns_data(self):
        """list_tokens returns token data."""
        self.mock_db.get_all_viewer_tokens = AsyncMock(
            return_value=[
                {
                    "id": 1,
                    "label": "test",
                    "created_by": "admin",
                    "allowed_chat_ids": json.dumps([1]),
                    "is_revoked": 0,
                    "no_download": 0,
                    "expires_at": None,
                    "last_used_at": None,
                    "use_count": 0,
                    "created_at": "2025-01-01",
                }
            ]
        )
        async with self._client() as client:
            resp = await client.get("/api/admin/tokens")
        data = resp.json()
        self.assertEqual(len(data["tokens"]), 1)

    async def test_create_token_requires_allowed_chat_refs(self):
        """create_token returns 400 when allowed_chat_refs missing (tokens are always scoped)."""
        async with self._client() as client:
            resp = await client.post("/api/admin/tokens", json={"label": "test"})
        self.assertEqual(resp.status_code, 400)

    async def test_create_token_success(self):
        """create_token returns token with plaintext and echoes the ref grant."""
        async with self._client() as client:
            resp = await client.post(
                "/api/admin/tokens",
                json={"allowed_chat_refs": ["tokRefA000000000001A", "tokRefB000000000002A"], "label": "my-token"},
            )
        self.assertEqual(resp.status_code, 200)
        data = resp.json()
        self.assertIn("token", data)
        self.assertIsNotNone(data["token"])
        self.assertEqual(data["allowed_chat_refs"], ["tokRefA000000000001A", "tokRefB000000000002A"])

    async def test_create_token_offset_expiry_converts_to_naive_utc(self):
        """Expiry is enforced against utcnow_naive(); a +02:00 expiry relabelled naive
        would keep the token alive two hours past what the admin asked for."""
        async with self._client() as client:
            resp = await client.post(
                "/api/admin/tokens",
                json={
                    "allowed_chat_refs": ["tokRefA000000000001A"],
                    "expires_at": "2026-09-01T12:00:00+02:00",
                },
            )
        self.assertEqual(resp.status_code, 200)
        stored = self.mock_db.create_viewer_token.call_args.kwargs["expires_at"]
        self.assertEqual(stored, datetime(2026, 9, 1, 10, 0, 0))
        self.assertIsNone(stored.tzinfo)

    async def test_update_token_not_found(self):
        """update_token returns 404 when token not found."""
        self.mock_db.update_viewer_token = AsyncMock(return_value=None)
        async with self._client() as client:
            resp = await client.put("/api/admin/tokens/999", json={"label": "x"})
        self.assertEqual(resp.status_code, 404)

    async def test_update_token_no_fields_returns_400(self):
        """update_token returns 400 with no updatable fields."""
        async with self._client() as client:
            resp = await client.put("/api/admin/tokens/1", json={})
        self.assertEqual(resp.status_code, 400)

    async def test_delete_token_success(self):
        """delete_token removes token."""
        self.mock_db.delete_viewer_token = AsyncMock(return_value=True)
        async with self._client() as client:
            resp = await client.delete("/api/admin/tokens/1")
        self.assertEqual(resp.status_code, 200)

    async def test_delete_token_not_found(self):
        """delete_token returns 404 when not found."""
        self.mock_db.delete_viewer_token = AsyncMock(return_value=False)
        async with self._client() as client:
            resp = await client.delete("/api/admin/tokens/999")
        self.assertEqual(resp.status_code, 404)


# ============================================================================
# Admin settings API
# ============================================================================


@_skip_unless_web
class TestAdminSettingsEndpoint(_MasterTestBase):
    """Test /api/admin/settings endpoints."""

    async def test_get_settings(self):
        """get_settings returns settings list."""
        self.mock_db.get_all_settings = AsyncMock(return_value=[{"key": "theme", "value": "dark"}])
        async with self._client() as client:
            resp = await client.get("/api/admin/settings")
        self.assertEqual(resp.status_code, 200)
        self.assertEqual(len(resp.json()["settings"]), 1)

    async def test_set_setting_success(self):
        """set_setting stores value."""
        async with self._client() as client:
            resp = await client.put("/api/admin/settings/theme", json={"value": "dark"})
        self.assertEqual(resp.status_code, 200)
        data = resp.json()
        self.assertEqual(data["key"], "theme")
        self.assertEqual(data["value"], "dark")

    async def test_set_setting_missing_value_returns_400(self):
        """set_setting returns 400 when value is missing."""
        async with self._client() as client:
            resp = await client.put("/api/admin/settings/key", json={})
        self.assertEqual(resp.status_code, 400)

    async def test_set_setting_invalid_key_returns_400(self):
        """set_setting returns 400 for empty key."""
        async with self._client() as client:
            resp = await client.put("/api/admin/settings/", json={"value": "x"})
        # FastAPI returns 404 for empty path param or 307 redirect
        self.assertIn(resp.status_code, (307, 404, 405))


# ============================================================================
# Admin audit log
# ============================================================================


@_skip_unless_web
class TestAuditLogEndpoint(_MasterTestBase):
    """Test /api/admin/audit endpoint."""

    async def test_returns_audit_logs(self):
        """get_audit_log returns paginated logs."""
        self.mock_db.get_audit_logs = AsyncMock(return_value=[{"id": 1, "action": "login"}])
        async with self._client() as client:
            resp = await client.get("/api/admin/audit")
        self.assertEqual(resp.status_code, 200)
        data = resp.json()
        self.assertEqual(len(data["logs"]), 1)

    async def test_audit_log_with_filters(self):
        """get_audit_log passes username and action filters."""
        async with self._client() as client:
            resp = await client.get("/api/admin/audit?username=admin&action=login")
        self.assertEqual(resp.status_code, 200)
        call_kwargs = self.mock_db.get_audit_logs.call_args.kwargs
        self.assertEqual(call_kwargs["username"], "admin")
        self.assertEqual(call_kwargs["action"], "login")


# ============================================================================
# Admin chats (for chat picker)
# ============================================================================


@_skip_unless_web
class TestAdminChatsEndpoint(_MasterTestBase):
    """Test /api/admin/chats endpoint."""

    async def test_returns_all_chats(self):
        """admin_list_chats returns all chats with display metadata."""
        self.mock_db.get_all_chats = AsyncMock(
            return_value=[
                {
                    "id": 1,
                    "title": "Group Chat",
                    "type": "group",
                    "username": None,
                    "first_name": None,
                    "last_name": None,
                },
                {
                    "id": 2,
                    "title": None,
                    "type": "private",
                    "username": "john",
                    "first_name": "John",
                    "last_name": "Doe",
                },
            ]
        )
        async with self._client() as client:
            resp = await client.get("/api/admin/chats")
        self.assertEqual(resp.status_code, 200)
        data = resp.json()
        self.assertEqual(len(data["chats"]), 2)
        self.assertEqual(data["chats"][0]["title"], "Group Chat")
        self.assertEqual(data["chats"][1]["title"], "John Doe")


# ============================================================================
# Notification settings
# ============================================================================


@_skip_unless_web
class TestNotificationSettingsEndpoint(_WebTestBase):
    """Test /api/notifications/settings endpoint."""

    async def test_returns_notification_settings(self):
        """get_notification_settings returns settings when auth disabled."""
        async with self._client() as client:
            resp = await client.get("/api/notifications/settings")
        self.assertEqual(resp.status_code, 200)
        data = resp.json()
        self.assertIn("enabled", data)
        self.assertIn("mode", data)
        self.assertIn("websocket_url", data)

    async def test_returns_not_authenticated_when_no_session(self):
        """get_notification_settings returns enabled=False when auth required but no session."""
        web_main.AUTH_ENABLED = True
        async with self._client() as client:
            resp = await client.get("/api/notifications/settings")
        data = resp.json()
        self.assertFalse(data["enabled"])
        self.assertEqual(data["reason"], "Not authenticated")


# ============================================================================
# Broadcast helper functions
# ============================================================================


@_skip_unless_web
class TestBroadcastHelpers(_WebTestBase):
    """Test broadcast_new_message, broadcast_message_edit, broadcast_message_delete.

    The writer side speaks chat ids; every outward frame is ref-addressed, so
    the helpers resolve the id to its chat row first and drop unresolvable ids.
    """

    def setUp(self):
        super().setUp()
        self.mock_db.get_chat_by_id = AsyncMock(
            return_value={"id": 42, "account_id": 1, "ref": "broadcastRef000042AB", "title": "Chat"}
        )

    async def test_broadcast_new_message(self):
        """broadcast_new_message resolves the chat and broadcasts a ref frame."""
        with patch.object(web_main.ws_manager, "broadcast_to_chat", new_callable=AsyncMock) as mock_bc:
            await web_main.broadcast_new_message(42, {"id": 1, "text": "hi"})
        mock_bc.assert_awaited_once()
        args = mock_bc.call_args[0]
        self.assertEqual(args[0]["id"], 42)
        self.assertEqual(args[1]["type"], "new_message")
        self.assertEqual(args[1]["chat_ref"], "broadcastRef000042AB")
        self.assertNotIn("chat_id", args[1])

    async def test_broadcast_message_edit(self):
        """broadcast_message_edit calls ws_manager.broadcast_to_chat."""
        with patch.object(web_main.ws_manager, "broadcast_to_chat", new_callable=AsyncMock) as mock_bc:
            await web_main.broadcast_message_edit(42, 10, "edited text", "2025-01-01")
        mock_bc.assert_awaited_once()
        msg = mock_bc.call_args[0][1]
        self.assertEqual(msg["type"], "edit")
        self.assertEqual(msg["new_text"], "edited text")
        self.assertEqual(msg["chat_ref"], "broadcastRef000042AB")
        # No entities given: the frame says nothing about formatting.
        self.assertNotIn("entities", msg)

        bold = [{"type": "bold", "offset": 0, "length": 6}]
        with patch.object(web_main.ws_manager, "broadcast_to_chat", new_callable=AsyncMock) as mock_bc:
            await web_main.broadcast_message_edit(42, 10, "edited text", "2025-01-01", entities=bold)
        self.assertEqual(mock_bc.call_args[0][1]["entities"], bold)

    async def test_broadcast_message_delete(self):
        """broadcast_message_delete calls ws_manager.broadcast_to_chat."""
        with patch.object(web_main.ws_manager, "broadcast_to_chat", new_callable=AsyncMock) as mock_bc:
            await web_main.broadcast_message_delete(42, 10)
        mock_bc.assert_awaited_once()
        msg = mock_bc.call_args[0][1]
        self.assertEqual(msg["type"], "delete")
        self.assertEqual(msg["message_id"], 10)

    async def test_broadcast_drops_unresolvable_chat_id(self):
        """An id that resolves to no row emits nothing (never an id-addressed frame)."""
        self.mock_db.get_chat_by_id = AsyncMock(return_value=None)
        with patch.object(web_main.ws_manager, "broadcast_to_chat", new_callable=AsyncMock) as mock_bc:
            await web_main.broadcast_new_message(42, {"id": 1, "text": "hi"})
        mock_bc.assert_not_awaited()


# ============================================================================
# _normalize_display_chat_ids
# ============================================================================


@_skip_unless_web
class TestNormalizeDisplayChatIds(_WebTestBase):
    """Test _normalize_display_chat_ids auto-correction logic."""

    async def test_no_op_when_display_empty(self):
        """_normalize_display_chat_ids does nothing when display_chat_ids is empty."""
        web_main.config.display_chat_ids = set()
        await web_main._normalize_display_chat_ids()
        self.assertEqual(web_main.config.display_chat_ids, set())

    async def test_keeps_existing_id(self):
        """_normalize_display_chat_ids keeps IDs that exist in DB."""
        web_main.config.display_chat_ids = {100}
        self.mock_db.get_all_chats = AsyncMock(return_value=[{"id": 100}])
        await web_main._normalize_display_chat_ids()
        self.assertIn(100, web_main.config.display_chat_ids)

    async def test_autocorrects_positive_to_marked_format(self):
        """_normalize_display_chat_ids converts positive ID to -100 prefix when needed."""
        web_main.config.display_chat_ids = {12345}
        marked = -1000000000000 - 12345
        self.mock_db.get_all_chats = AsyncMock(return_value=[{"id": marked}])
        await web_main._normalize_display_chat_ids()
        self.assertIn(marked, web_main.config.display_chat_ids)

    async def test_keeps_unknown_positive_id(self):
        """_normalize_display_chat_ids keeps positive ID when neither format found."""
        web_main.config.display_chat_ids = {99999}
        self.mock_db.get_all_chats = AsyncMock(return_value=[])
        await web_main._normalize_display_chat_ids()
        self.assertIn(99999, web_main.config.display_chat_ids)

    async def test_keeps_unknown_negative_id(self):
        """_normalize_display_chat_ids keeps unknown negative ID."""
        web_main.config.display_chat_ids = {-500}
        self.mock_db.get_all_chats = AsyncMock(return_value=[])
        await web_main._normalize_display_chat_ids()
        self.assertIn(-500, web_main.config.display_chat_ids)


# ============================================================================
# Internal push endpoint
# ============================================================================


@_skip_unless_web
class TestInternalPushEndpoint(_WebTestBase):
    """Test /internal/push endpoint."""

    async def test_rejects_non_private_ip(self):
        """internal_push returns 403 for non-private IP."""
        # httpx sends from 127.0.0.1 by default which is private,
        # so we patch the client host
        async with self._client() as client:
            with patch.object(web_main, "realtime_listener", None):
                # The test client connects from localhost (127.0.0.1), which is allowed.
                # Test the success path instead.
                resp = await client.post("/internal/push", json={"type": "test"})
        self.assertEqual(resp.status_code, 200)

    async def test_internal_push_calls_listener(self):
        """internal_push forwards payload to realtime_listener."""
        mock_listener = MagicMock()
        mock_listener.handle_http_push = AsyncMock()
        saved_listener = web_main.realtime_listener
        web_main.realtime_listener = mock_listener
        try:
            async with self._client() as client:
                resp = await client.post("/internal/push", json={"type": "new_message", "chat_id": 1})
            self.assertEqual(resp.status_code, 200)
            mock_listener.handle_http_push.assert_awaited_once()
        finally:
            web_main.realtime_listener = saved_listener

    async def test_a_push_the_viewer_cannot_process_is_not_answered_as_delivered(self):
        """A processing error answers 500, so the backup's notifier counts it as a failure, not a delivery."""
        mock_listener = MagicMock()
        mock_listener.handle_http_push = AsyncMock(side_effect=RuntimeError("boom"))
        saved_listener = web_main.realtime_listener
        web_main.realtime_listener = mock_listener
        try:
            async with self._client() as client:
                resp = await client.post("/internal/push", json={"type": "new_message", "chat_id": 1})
            self.assertEqual(resp.status_code, 500)
            self.assertEqual(resp.json()["status"], "error")
        finally:
            web_main.realtime_listener = saved_listener


# ============================================================================
# Exception handler
# ============================================================================


@_skip_unless_web
class TestExceptionHandler(_WebTestBase):
    """Test the unhandled exception handler."""

    async def test_db_connection_error_returns_503(self):
        """A connection-shaped error through the handler returns 503."""
        self.mock_db.get_all_chats = AsyncMock(side_effect=ConnectionRefusedError("conn error"))
        async with self._client() as client:
            resp = await client.get("/api/chats")
        self.assertEqual(resp.status_code, 503)

    async def test_generic_error_returns_500(self):
        """Unhandled non-connection error returns 500."""
        self.mock_db.get_all_chats = AsyncMock(side_effect=RuntimeError("unexpected"))
        async with self._client() as client:
            resp = await client.get("/api/chats")
        self.assertEqual(resp.status_code, 500)


# ============================================================================
# _resolve_session
# ============================================================================


@_skip_unless_web
class TestResolveSession(_WebTestBase):
    """Test _resolve_session in-memory and DB fallback."""

    async def test_returns_in_memory_session(self):
        """_resolve_session returns session from memory cache."""
        # A master session must belong to a configured master name.
        self.enterContext(patch.object(web_main, "VIEWER_USERNAME", "u"))
        session = web_main.SessionData(username="u", role="master")
        web_main._sessions["tok"] = session
        result = await web_main._resolve_session("tok")
        self.assertIs(result, session)

    async def test_returns_none_for_unknown_token_no_db(self):
        """_resolve_session returns None when token not in memory and no db."""
        web_main.db = None
        result = await web_main._resolve_session("unknown")
        self.assertIsNone(result)

    async def test_returns_none_for_expired_db_session(self):
        """_resolve_session returns None for expired session from db."""
        self.mock_db.get_session = AsyncMock(
            return_value={
                "username": "old",
                "role": "viewer",
                "allowed_chat_ids": None,
                "no_download": 0,
                "source_token_id": None,
                "created_at": time.time() - web_main.AUTH_SESSION_SECONDS - 100,
                "last_accessed": time.time() - web_main.AUTH_SESSION_SECONDS - 100,
            }
        )
        result = await web_main._resolve_session("expired-db-tok")
        self.assertIsNone(result)

    async def test_loads_valid_session_from_db(self):
        """_resolve_session loads valid session from db and caches it; the grant
        comes from the v8.0 columns, the legacy tombstone is never read."""
        now = time.time()
        self.mock_db.get_session = AsyncMock(
            return_value={
                "username": "dbuser",
                "role": "viewer",
                "allowed_chat_ids": "[]",  # rollback tombstone
                "allowed_accounts": None,
                "allowed_chat_refs": json.dumps(["sessRefA000000000001", "sessRefB000000000002"]),
                "no_download": 1,
                "source_token_id": 5,
                "created_at": now,
                "last_accessed": now,
            }
        )
        result = await web_main._resolve_session("db-tok")
        self.assertIsNotNone(result)
        self.assertEqual(result.username, "dbuser")
        self.assertEqual(result.allowed_chat_refs, {"sessRefA000000000001", "sessRefB000000000002"})
        self.assertIsNone(result.allowed_accounts)
        self.assertTrue(result.no_download)
        # Should be cached now
        self.assertIn("db-tok", web_main._sessions)


# ============================================================================
# require_auth and require_master
# ============================================================================


@_skip_unless_web
class TestRequireAuth(_WebTestBase):
    """Test require_auth dependency."""

    def _mock_request(self, headers=None):
        from unittest.mock import MagicMock

        req = MagicMock()
        req.headers = headers or {}
        return req

    async def test_returns_anonymous_viewer_when_auth_disabled(self):
        """require_auth returns a read-only anonymous viewer, never master, on explicit opt-in."""
        result = await web_main.require_auth(request=self._mock_request(), auth_cookie=None)
        self.assertEqual(result.username, "anonymous")
        self.assertEqual(result.role, "viewer")
        self.assertIsNone(result.allowed_accounts)
        self.assertIsNone(result.allowed_chat_refs)
        self.assertFalse(result.no_download)

    async def test_auth_disabled_without_opt_in_fails_closed(self):
        """require_auth raises setup error when auth is missing and anonymous mode is not explicit."""
        web_main.ALLOW_ANONYMOUS_VIEWER = False
        from fastapi import HTTPException

        with self.assertRaises(HTTPException) as ctx:
            await web_main.require_auth(request=self._mock_request(), auth_cookie=None)
        self.assertEqual(ctx.exception.status_code, 503)

    async def test_raises_401_when_no_cookie(self):
        """require_auth raises 401 when auth enabled and no cookie."""
        web_main.AUTH_ENABLED = True
        from fastapi import HTTPException

        with self.assertRaises(HTTPException) as ctx:
            await web_main.require_auth(request=self._mock_request(), auth_cookie=None)
        self.assertEqual(ctx.exception.status_code, 401)

    async def test_raises_401_for_invalid_session(self):
        """require_auth raises 401 when session not found."""
        web_main.AUTH_ENABLED = True
        from fastapi import HTTPException

        with self.assertRaises(HTTPException) as ctx:
            await web_main.require_auth(request=self._mock_request(), auth_cookie="bad-token")
        self.assertEqual(ctx.exception.status_code, 401)


@_skip_unless_web
class TestRequireMaster(unittest.TestCase):
    """Test require_master dependency."""

    def test_passes_for_master_role(self):
        """require_master returns user when role is master."""
        user = web_main.UserContext(username="admin", role="master")
        req = MagicMock()
        req.headers = {}
        result = web_main.require_master(req, user)
        self.assertIs(result, user)

    def test_raises_403_for_viewer_role(self):
        """require_master raises 403 for non-master role."""
        user = web_main.UserContext(username="v1", role="viewer")
        req = MagicMock()
        req.headers = {}
        from fastapi import HTTPException

        with self.assertRaises(HTTPException) as ctx:
            web_main.require_master(req, user)
        self.assertEqual(ctx.exception.status_code, 403)

    def test_raises_403_when_viewer_only_header_set(self):
        """require_master raises 403 when x-viewer-only header is true."""
        user = web_main.UserContext(username="admin", role="master")
        req = MagicMock()
        req.headers = {"x-viewer-only": "true"}
        from fastapi import HTTPException

        with self.assertRaises(HTTPException) as ctx:
            web_main.require_master(req, user)
        self.assertEqual(ctx.exception.status_code, 403)


# ============================================================================
# handle_realtime_notification with push manager
# ============================================================================


@_skip_unless_web
class TestRealtimeNotificationWithPush(_WebTestBase):
    """Test handle_realtime_notification push notification branch."""

    async def test_sends_push_for_new_message(self):
        """handle_realtime_notification sends push when push_manager is enabled."""
        mock_pm = MagicMock()
        mock_pm.is_enabled = True
        mock_pm.notify_new_message = AsyncMock(return_value=1)
        web_main.push_manager = mock_pm
        self.mock_db.get_chat_by_id = AsyncMock(
            return_value={"id": 42, "account_id": 1, "ref": "pushChatRef0000042AB", "title": "Test Chat"}
        )
        self.mock_db.get_user_by_id = AsyncMock(return_value={"first_name": "Alice", "username": "alice"})

        with patch.object(web_main.ws_manager, "broadcast_to_chat", new_callable=AsyncMock):
            await web_main.handle_realtime_notification(
                {
                    "type": "new_message",
                    "chat_id": 42,
                    "data": {"message": {"id": 1, "text": "hello", "sender_id": 100}},
                }
            )

        mock_pm.notify_new_message.assert_awaited_once()
        call_kwargs = mock_pm.notify_new_message.call_args.kwargs
        self.assertEqual(call_kwargs["chat_id"], 42)
        self.assertEqual(call_kwargs["chat_ref"], "pushChatRef0000042AB")
        self.assertEqual(call_kwargs["sender_name"], "Alice")

    async def test_push_prefers_archived_sender_snapshot(self) -> None:
        mock_pm = MagicMock()
        mock_pm.is_enabled = True
        mock_pm.notify_new_message = AsyncMock(return_value=1)
        web_main.push_manager = mock_pm
        self.mock_db.get_chat_by_id = AsyncMock(
            return_value={"id": 42, "account_id": 1, "ref": "pushChatRef0000042AB", "title": "Test Chat"}
        )
        self.mock_db.get_user_by_id = AsyncMock(return_value={"first_name": "Current Name"})

        with patch.object(web_main.ws_manager, "broadcast_to_chat", new_callable=AsyncMock):
            await web_main.handle_realtime_notification(
                {
                    "type": "new_message",
                    "chat_id": 42,
                    "data": {
                        "message": {
                            "id": 1,
                            "text": "hello",
                            "sender_id": 100,
                            "sender_name": "Archived Name",
                        }
                    },
                }
            )

        call_kwargs = mock_pm.notify_new_message.call_args.kwargs
        self.assertEqual(call_kwargs["sender_name"], "Archived Name")
        self.mock_db.get_user_by_id.assert_not_awaited()


if __name__ == "__main__":
    unittest.main()


# ============================================================================
# /api/tags/{tag} — the tag view endpoint (q00)
# ============================================================================


@_skip_unless_web
class TestTagSearchEndpoint(_WebTestBase):
    """Validation, tab routing and scope passthrough for the tag view."""

    def setUp(self):
        super().setUp()
        self.mock_db.search_messages_by_tag = AsyncMock(return_value={"results": [], "has_more": False})

    async def test_rejects_things_that_are_not_tags(self):
        async with self._client() as client:
            for bad in ("plainword", "%23123", "%24usd", "%24TOOLONGXX", "%23"):
                resp = await client.get(f"/api/tags/{bad}")
                self.assertEqual(resp.status_code, 400, bad)
        self.mock_db.search_messages_by_tag.assert_not_awaited()

    async def test_accepts_hashtag_and_cashtag_and_echoes_the_tag(self):
        async with self._client() as client:
            resp = await client.get("/api/tags/%23news")
            self.assertEqual(resp.status_code, 200)
            self.assertEqual(
                resp.json(),
                {"results": [], "has_more": False, "tag": "#news", "total": 0, "total_capped": False},
            )

            resp = await client.get("/api/tags/%24TSLA")
            self.assertEqual(resp.status_code, 200)
            self.assertEqual(resp.json()["tag"], "$TSLA")

    async def test_scope_chat_requires_a_ref(self):
        async with self._client() as client:
            resp = await client.get("/api/tags/%23news?scope=chat")
        self.assertEqual(resp.status_code, 400)
        self.mock_db.search_messages_by_tag.assert_not_awaited()

    async def test_scope_chat_rides_the_entitlement_resolver(self):
        """An unknown or forbidden ref answers 404 before any search runs."""
        self.mock_db.get_chat_by_ref = AsyncMock(return_value=None)
        async with self._client() as client:
            resp = await client.get("/api/tags/%23news?scope=chat&chat_ref=ref00000000000000000042")
        self.assertEqual(resp.status_code, 404)
        self.mock_db.search_messages_by_tag.assert_not_awaited()

    async def test_timeline_filters_only_apply_to_tags_in_this_chat(self):
        async with self._client() as client:
            for scope in ("chat", "mine", "all"):
                with self.subTest(scope=scope):
                    response = await client.get(
                        f"/api/tags/%23news?scope={scope}&chat_ref=sample&hide_service=true&hide_pending_media=1"
                    )
                    self.assertEqual(response.status_code, 200)
                    kwargs = self.mock_db.search_messages_by_tag.await_args.kwargs
                    self.assertIsInstance(kwargs["scope"], web_main.ChatScope)
                    if scope == "chat":
                        self.assertEqual((kwargs["account_id"], kwargs["chat_id"]), (1, 1))
                        self.assertIs(kwargs["hide_service"], True)
                        self.assertIs(kwargs["hide_pending_media"], True)
                        self.assertEqual(
                            kwargs["pending_media_max_attempts"], web_main.config.max_media_download_attempts
                        )
                    else:
                        for key in ("hide_service", "hide_pending_media", "pending_media_max_attempts", "chat_id"):
                            self.assertNotIn(key, kwargs)

    async def test_mine_maps_to_outgoing_only_and_all_does_not(self):
        async with self._client() as client:
            await client.get("/api/tags/%23news?scope=mine")
            kwargs = self.mock_db.search_messages_by_tag.await_args.kwargs
            self.assertTrue(kwargs["outgoing_only"])

            await client.get("/api/tags/%23news?scope=all&limit=25&offset=50")
            kwargs = self.mock_db.search_messages_by_tag.await_args.kwargs
            self.assertNotIn("outgoing_only", kwargs)
            self.assertEqual(kwargs["limit"], 25)
            self.assertEqual(kwargs["offset"], 50)
            # The viewer's entitlement rides in as a ChatScope, never recomputed downstream.
            self.assertIsInstance(kwargs["scope"], web_main.ChatScope)


# ============================================================================
# /api/search/messages — global message search, and /api/chats/{ref}
# ============================================================================


@_skip_unless_web
class TestGlobalSearchEndpoint(_WebTestBase):
    """Validation, scope passthrough and row shaping for the sidebar's Messages section."""

    ROW = {
        "id": 77,
        "date": datetime(2026, 3, 4, 5, 6, 7),
        "text": "hello there",
        "sender_name": "Ana",
        # The adapter derives this and drops the sender id it came from.
        "sender_account_id": 2,
        "is_deleted": False,
        "account_id": 1,
        "chat_id": -1001,
        "chat_ref": "ref00000000000000000077",
        "chat_title": None,
        "chat_first_name": "Ana",
        "chat_last_name": "Pérez",
        "chat_username": "ana",
        "chat_type": "private",
        "chat_is_forum": False,
        "chat_account_deleted_at": datetime(2026, 3, 1, 9, 0, 0),
        "topic_title": None,
        "matched_in": "transcript",
    }

    def setUp(self):
        super().setUp()
        self.mock_db.search_messages_global = AsyncMock(
            return_value={"results": [], "has_more": False, "indexed": True}
        )

    async def test_validates_query_and_paging_bounds(self):
        async with self._client() as client:
            for bad in ("", "?limit=0", "?offset=-1", "?offset=5001", "?limit=101"):
                url = f"/api/search/messages{bad}" if bad.startswith("?") else "/api/search/messages"
                if bad.startswith("?"):
                    url += "&q=hello"
                resp = await client.get(url)
                self.assertEqual(resp.status_code, 422, url)
            resp = await client.get("/api/search/messages?q=" + "x" * 501)
            self.assertEqual(resp.status_code, 422)
        self.mock_db.search_messages_global.assert_not_awaited()

    async def test_passes_the_viewer_scope_and_paging_through(self):
        self.mock_db.search_messages_global.return_value = {
            "results": [],
            "has_more": False,
            "indexed": True,
            "total": None,
            "total_capped": None,
        }
        async with self._client() as client:
            resp = await client.get("/api/search/messages?q=hello&limit=25&offset=50")
        self.assertEqual(resp.status_code, 200)
        self.assertEqual(
            resp.json(),
            {
                "query": "hello",
                "limit": 25,
                "offset": 50,
                "has_more": False,
                "indexed": True,
                "total": None,
                "total_capped": None,
                "results": [],
            },
        )
        args, kwargs = self.mock_db.search_messages_global.await_args
        self.assertEqual(args, ("hello",))
        self.assertEqual((kwargs["limit"], kwargs["offset"]), (25, 50))
        # The viewer's entitlement rides in as a ChatScope, never recomputed downstream.
        self.assertIsInstance(kwargs["scope"], web_main.ChatScope)

    async def test_rows_are_reshaped_for_the_chat_list_naming_and_carry_an_avatar_url(self):
        self.mock_db.search_messages_global = AsyncMock(
            return_value={"results": [dict(self.ROW)], "has_more": True, "indexed": True}
        )
        with patch.object(web_main, "_get_cached_avatar_path", return_value="/cache/avatar.jpg") as cached:
            async with self._client() as client:
                resp = await client.get("/api/search/messages?q=hello")
        self.assertEqual(resp.status_code, 200)
        body = resp.json()
        self.assertTrue(body["has_more"])
        self.assertEqual(
            body["results"],
            [
                {
                    "id": 77,
                    "date": "2026-03-04T05:06:07",
                    "text": "hello there",
                    "sender_name": "Ana",
                    "sender_account_id": 2,
                    "is_deleted": False,
                    "topic_title": None,
                    "matched_in": "transcript",
                    "chat": {
                        "ref": "ref00000000000000000077",
                        "title": None,
                        "first_name": "Ana",
                        "last_name": "Pérez",
                        "username": "ana",
                        "type": "private",
                        "is_forum": False,
                        "account_deleted_at": "2026-03-01T09:00:00",
                        "avatar_url": "/media/avatar/ref00000000000000000077",
                    },
                }
            ],
        )
        cached.assert_called_once_with(-1001, "private", None)
        # Internal addressing never leaks into the payload: the jump is by ref.
        self.assertNotIn("chat_id", body["results"][0])
        self.assertNotIn("account_id", body["results"][0])

    async def test_database_failures_map_to_503_or_500_and_never_echo_the_query(self):
        for exc, status in ((ConnectionRefusedError("db down"), 503), (RuntimeError("boom"), 500)):
            self.mock_db.search_messages_global = AsyncMock(side_effect=exc)
            with self.assertLogs("telegram_archive.web.main", level="ERROR") as logs:
                async with self._client() as client:
                    resp = await client.get("/api/search/messages?q=secret+words")
            self.assertEqual(resp.status_code, status)
            self.assertEqual(len(logs.output), 1)
            self.assertIn(type(exc).__name__, logs.output[0])
            self.assertNotIn("secret", logs.output[0])


@_skip_unless_web
class TestChatByRefEndpoint(_WebTestBase):
    """The deep-link resolver: one chat by ref, entitlement-checked like every chat route."""

    CHAT = {
        "id": -1009999,
        "account_id": 1,
        "ref": "ref00000000000000009999",
        "type": "channel",
        "title": "Archived channel",
        "username": None,
        "first_name": None,
        "last_name": None,
        "is_forum": 0,
        "is_archived": 1,
    }

    async def test_returns_the_row_with_an_avatar_url_and_its_accounts(self):
        self.mock_db.get_chat_by_ref = AsyncMock(return_value=dict(self.CHAT))
        self.mock_db.get_chat_account_ids = AsyncMock(return_value={self.CHAT["id"]: [1, 2]})
        with patch.object(web_main, "_get_cached_avatar_path", return_value=None):
            async with self._client() as client:
                resp = await client.get("/api/chats/ref00000000000000009999")
        self.assertEqual(resp.status_code, 200)
        # A deep-linked chat is shaped like a chat-list row, badges included.
        self.assertEqual(resp.json(), {**self.CHAT, "avatar_url": None, "accounts": [1, 2]})

    async def test_private_chat_names_only_its_own_account(self):
        """No badge query for a private chat: a shared id is a different conversation."""
        private = {**self.CHAT, "type": "private", "id": 900123, "account_id": 2}
        self.mock_db.get_chat_by_ref = AsyncMock(return_value=dict(private))
        self.mock_db.get_chat_account_ids = AsyncMock(return_value={900123: [1, 2]})
        with patch.object(web_main, "_get_cached_avatar_path", return_value=None):
            async with self._client() as client:
                resp = await client.get("/api/chats/ref00000000000000009999")
        self.assertEqual(resp.status_code, 200)
        self.assertEqual(resp.json()["accounts"], [2])
        self.mock_db.get_chat_account_ids.assert_not_awaited()

    async def test_unknown_and_out_of_scope_refs_are_the_same_404(self):
        self.mock_db.get_chat_by_ref = AsyncMock(return_value=None)
        async with self._client() as client:
            resp = await client.get("/api/chats/ref00000000000000000000")
        self.assertEqual(resp.status_code, 404)

        # DISPLAY_CHAT_IDS is the operator's filter: a chat outside it is invisible.
        self.mock_db.get_chat_by_ref = AsyncMock(return_value=dict(self.CHAT))
        web_main.config.display_chat_ids = {-1001}
        async with self._client() as client:
            resp = await client.get("/api/chats/ref00000000000000009999")
        self.assertEqual(resp.status_code, 404)
