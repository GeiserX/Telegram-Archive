# SPDX-License-Identifier: GPL-3.0-or-later
"""Explicit request recipes, independent of the app's route table."""

from dataclasses import dataclass, field, replace
from urllib.parse import quote

EPOCH = 1735689600
CALLBACK = "/api/transcriptions/callback"
CHAT = "/api/chats/{chat_ref}"
MEDIA = "/media/{chat_ref}/{media_key}"
TRANSCRIPT = "/api/media/{media_id}/transcripts"
BUBBLE = CHAT + "/media/{media_key}/transcripts"
VIEWERS = "/api/admin/viewers"
TOKENS = "/api/admin/tokens"
SOCKET = "/ws/updates"
DOCS = ("/docs", "/docs/oauth2-redirect", "/redoc", "/openapi.json")
ASSETS = [
    "apple-touch-icon.png",
    "favicon.ico",
    "icon-192.png",
    "icon-512.png",
    "manifest.json",
    "sw.js",
    "export/style.css",
    "i18n/en.json",
    "i18n/es.json",
    "i18n/languages.json",
    "i18n/zh-hans.json",
    "i18n/zh-hant.json",
    "wallpapers/pattern-dark.svg",
    "wallpapers/pattern-light.svg",
    "vendor/VENDOR-MANIFEST.txt",
    "vendor/flatpickr-4.6.13.min.css",
    "vendor/flatpickr-4.6.13.min.js",
    "vendor/lottie-web-5.13.0.LICENSE.md",
    "vendor/lottie_light_canvas-5.13.0.min.js",
    "vendor/moment-2.29.4.min.js",
    "vendor/moment-timezone-with-data-1970-2030-0.5.43.min.js",
    "vendor/tailwindcss-play-3.4.17.js",
    "vendor/vue-3.5.41.global.prod.js",
]
PARAMS = dict(
    chat_ref="sample-room",
    message_id="1",
    media_key="1_photo",
    size="320",
    document_id="8",
    media_id="sample-voice",
    tag="#sample",
    key="sample",
    viewer_id="created-viewer",
    token_id="created-token",
    cursor="next",
    state="pending",
    code="sample-code",
)


@dataclass(frozen=True)
class Case:
    method: str
    target: str
    status: int = 200
    body: dict | None = None
    params: dict = field(default_factory=dict)
    headers: dict = field(default_factory=dict)
    # Middleware, wrong-method and absent-route probes never count toward inventory.
    extra: bool = False

    @property
    def operation(self):
        return self.method, self.target.partition("?")[0]

    @property
    def url(self):
        values = {k: quote(v, safe="/" if k == "path" else "") for k, v in (PARAMS | self.params).items()}
        return self.target.format_map(values)


@dataclass(frozen=True)
class Scenario:
    name: str
    steps: list[Case]
    fixture: str = "archive"
    callback: bool = False


def get(target, status=200, **params):
    return Case("GET", target, status, params=params)


def post(path, status=200, body=None, **params):
    return Case("POST", path, status, body, params)


def scenarios(password):
    login = post("/api/login", body={"username": "sample-admin", "password": password})
    public = [
        get("/"),
        get("/sw.js"),
        get("/api/health"),
        get("/api/auth/check"),
        get("/api/notifications/settings"),
        get("/api/push/config"),
        get("/api/oidc/login", 404),
        get("/api/oidc/callback?error=cancelled", 404),
        Case("POST", CALLBACK, 404, extra=True),
        Case("GET", "/missing", 404, extra=True),
        Case("GET", "/api/health/", 307, extra=True),
        Case("HEAD", "/api/health", 405, extra=True),
        Case("POST", "/static/sw.js", 405, extra=True),
        get("/static/{path}", 404, path="missing"),
        get("/api/accounts", 401),
        get("/api/admin/settings", 401),
        post("/api/login", 400, {}),
        post("/auth/token", 400, {}),
        Case("WS", SOCKET, 403),
    ]
    for method in ("GET", "HEAD"):
        public.extend(Case(method, path) for path in DOCS)
        public.extend(Case(method, "/static/{path}", params={"path": path}) for path in ASSETS)
    for method, status in [("GET", 200), ("PATCH", 400)]:
        public.append(
            Case(
                "OPTIONS",
                "/api/chats",
                status,
                headers={"Origin": "https://sample.invalid", "Access-Control-Request-Method": method},
                extra=True,
            )
        )
    yield Scenario(
        "public",
        [*public, login, get("/api/chats"), get("/api/accounts"), get(CHAT, 404), post("/api/logout")],
        "empty",
    )

    yield Scenario(
        "browse",
        [
            login,
            get("/api/auth/check"),
            get("/api/accounts"),
            get("/api/chats?limit=1"),
            get("/api/chats?limit=0", 422),
            get(CHAT),
            get(CHAT, chat_ref="other-room"),
            get(CHAT, 404, chat_ref="missing"),
            get("/api/folders"),
            get("/api/archived/count"),
            get(CHAT + "/topics"),
            get(CHAT + "/avatars"),
            get(CHAT + "/messages"),
            get(CHAT + "/messages?hide_pending_media=1"),
            get(CHAT + "/messages?hide_service=true"),
            get(CHAT + "/messages?hide_service=1&hide_pending_media=1&after_id=0"),
            get(CHAT + "/messages?hide_service=1&before_id=3"),
            get(CHAT + "/messages?hide_pending_media=maybe", 422),
            get(CHAT + "/messages/search-count?q=sample&hide_pending_media=1"),
            get(CHAT + "/messages/search-count?q=sample&hide_service=1"),
            get(CHAT + "/messages/search-count?q=sample&hide_service=maybe", 422),
            get(CHAT + "/messages?deleted_only=true"),
            get(CHAT + "/messages?edited_only=true"),
            get(CHAT + "/messages?before_date=invalid", 400),
            get(CHAT + "/messages/search-count?q=sample"),
            get(CHAT + "/pinned"),
            get(CHAT + "/messages/{message_id}/versions"),
            get(CHAT + "/messages/{message_id}/versions", 422, message_id="bad"),
            get(CHAT + "/messages/by-date?date=2024-01-02"),
            get(CHAT + "/messages/by-date?date=invalid", 400),
            get(CHAT + "/messages/dates?month=2024-01&timezone=UTC"),
            get(CHAT + "/messages/dates", 422),
            get("/api/search/messages?q=sample"),
            get("/api/search/messages", 422),
            get("/api/search/messages?q=&limit=101&offset=foo", 422),
            get("/api/search/messages?q=sample&limit=1_0&offset=0.0"),
            Case("HEAD", "/api/search/messages?q=sample", 405, extra=True),
            get("/api/tags/{tag}?scope=bad&limit=0&offset=-1", 422),
            get("/api/tags/{tag}?limit=20.0&offset=0_0"),
            Case("HEAD", "/api/tags/{tag}", 405, extra=True),
            get("/api/tags/{tag}"),
            get("/api/tags/{tag}?scope=chat&chat_ref={chat_ref}&hide_pending_media=1"),
            get("/api/tags/{tag}?scope=chat&chat_ref={chat_ref}&hide_service=1"),
            get("/api/tags/{tag}?scope=all&hide_pending_media=1&hide_service=1"),
            get("/api/tags/{tag}?hide_service=maybe", 422),
            get("/api/tags/{tag}", 400, tag="invalid"),
            get("/api/changes?limit=1"),
            get("/api/changes?cursor={cursor}"),
            get("/api/changes?cursor=invalid", 400),
            get(CHAT + "/stats"),
            get("/api/stats"),
            get("/api/status"),
            get(CHAT + "/export?format=json"),
            get(CHAT + "/export?format=bad", 400),
            get(CHAT + "/media"),
            get(CHAT + "/media?before_id=a&after_id=b", 400),
            get(CHAT + "/media/counts"),
            get("/api/custom-emoji?ids=8"),
            get("/api/custom-emoji?ids=0", 400),
            get("/media/emoji/{document_id}"),
            get("/media/avatar/{chat_ref}"),
            get("/media/avatar/{chat_ref}/{message_id}"),
            get("/media/thumb/{size}/{chat_ref}/{media_key}"),
            get(MEDIA),
            get(MEDIA + "?download=1"),
            get(MEDIA, 404, media_key="1_file"),
            get(MEDIA, 404, chat_ref="other-room"),
            Case("GET", MEDIA, 206, headers={"Range": "bytes=1-4"}),
            Case("GET", MEDIA, 416, headers={"Range": "bytes=99999-"}),
            Case("GET", MEDIA, 304, headers={"If-None-Match": "*"}),
            post("/media/open/{chat_ref}/{media_key}"),
            post("/media/open-path/{chat_ref}/{media_key}"),
            get("/api/transcription/status"),
            get(TRANSCRIPT),
            get(TRANSCRIPT, 404, media_id="missing"),
            get(BUBBLE),
            post(TRANSCRIPT, 409),
            post(BUBBLE, 409),
            post("/api/push/subscribe", 400, {}),
            post("/api/push/unsubscribe", 400, {}),
            post("/internal/push", 403, {}),
            post("/api/stats/refresh"),
            get("/api/stats"),
        ],
    )

    yield Scenario(
        "administration",
        [
            login,
            Case("GET", VIEWERS, 403, headers={"X-Viewer-Only": "true"}),
            get("/api/admin/chats"),
            get("/api/admin/audit"),
            get("/api/admin/audit?limit=0", 422),
            post(VIEWERS, 400, {}),
            post(VIEWERS, body={"username": "reader", "password": password, "allowed_accounts": [1]}),
            get(VIEWERS),
            Case("PUT", VIEWERS + "/{viewer_id}", 400, {}),
            Case("PUT", VIEWERS + "/{viewer_id}", body={"no_download": 1}),
            Case("DELETE", VIEWERS + "/{viewer_id}"),
            Case("DELETE", VIEWERS + "/{viewer_id}", 404),
            Case("PUT", "/api/admin/settings/{key}", 400, {}),
            Case("PUT", "/api/admin/settings/{key}", body={"value": 42}),
            get("/api/admin/settings"),
            post("/api/admin/sessions/end-all?keep_current=true"),
        ],
    )

    yield Scenario(
        "restricted",
        [
            login,
            post(TOKENS, 400, {}),
            post(TOKENS, body={"label": "sample", "allowed_chat_refs": ["sample-room"]}),
            get(TOKENS),
            Case("PUT", TOKENS + "/{token_id}", body={"no_download": 1}),
            post("/auth/token"),
            get("/api/auth/check"),
            get("/api/accounts"),
            get("/api/chats"),
            get(CHAT + "/messages"),
            get(CHAT, 404, chat_ref="other-room"),
            get(MEDIA, 403),
            get(BUBBLE, 403),
            get(CHAT + "/export", 403),
            get(TOKENS, 403),
            login,
            Case("DELETE", TOKENS + "/{token_id}"),
            Case("DELETE", TOKENS + "/{token_id}", 404),
            post("/auth/token", 401),
        ],
    )

    yield Scenario(
        "transcription",
        [
            login,
            get("/api/transcription/status"),
            post(TRANSCRIPT),
            post(BUBBLE, media_key="1_voice"),
            get(TRANSCRIPT),
            get(BUBBLE, media_key="1_voice"),
            post(CALLBACK, 400, {}),
            post(CALLBACK, 401, {}),
            post(CALLBACK, 204, {"type": "sample", "data": {}}),
        ],
        callback=True,
    )

    yield Scenario(
        "realtime",
        [
            login,
            Case("WS", SOCKET, 403, headers={"Origin": "https://other.invalid"}),
            Case("WS", SOCKET, 101),
            *[
                post("/internal/push", body={"type": kind, "account_id": 1, "chat_id": 7, "data": data})
                for kind, data in [
                    ("new_message", {"message": {"id": 1, "text": "sample"}}),
                    ("edit", {"message_id": 1, "new_text": "after"}),
                    ("pin", {"message_ids": [1]}),
                    ("reaction", {"message_id": 1, "reactions": []}),
                    ("transcript", {"message_id": 1, "status": "done"}),
                    ("delete", {"message_id": 1}),
                ]
            ],
            post("/api/logout"),
            get("/api/accounts", 401),
        ],
    )


def full_scenarios(password):
    """Replay the smoke suite, then probe each applicable route with valid path parameters."""
    smoke = list(scenarios(password))
    yield from smoke
    browse = next(item for item in smoke if item.name == "browse")
    yield replace(browse, fixture="legacy")

    successful = {}
    for item in smoke:
        for case in item.steps:
            if not case.extra and case.status == 200:
                successful.setdefault(case.operation, case)
    denials = []
    missing = []
    for (_, path), case in successful.items():
        if path.startswith("/api/admin/"):
            denials.append(replace(case, status=401, params={"viewer_id": "1", "token_id": "1"}))
        if "{chat_ref}" in path:
            missing.append(replace(case, status=404, params=case.params | {"chat_ref": "missing"}))
    login = browse.steps[0]
    yield Scenario("denials", denials)
    yield Scenario("missing", [login, *missing])
    yield Scenario("invalid", [login, Case("PUT", TOKENS + "/{token_id}", 400, {}, {"token_id": "1"})])

    # A numeric, globally classified address avoids DNS. We never trigger delivery.
    endpoint = "https://[2001:3::1]/sample"
    subscription = {"endpoint": endpoint, "keys": {"auth": "sample", "p256dh": "sample"}, "chat_ref": "sample-room"}
    yield Scenario(
        "push",
        [
            login,
            get("/api/push/config"),
            post("/api/push/subscribe", 404, subscription | {"chat_ref": "missing"}),
            post("/api/push/subscribe", body=subscription),
            post("/api/push/unsubscribe", body={"endpoint": endpoint}),
        ],
    )
    yield Scenario(
        "oidc",
        [
            get("/api/oidc/login", 302),
            get("/api/oidc/callback?code={code}&state={state}", 302),
            get("/api/auth/check"),
            get("/api/admin/chats"),
            post("/api/logout"),
            get("/api/accounts", 401),
        ],
    )
