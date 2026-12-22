"""
Configuration management for Telegram Backup Automation.
Loads and validates settings from environment variables.
"""

import json
import logging
import math
import mimetypes
import os
import platform
import re
import sys
import urllib.parse
from dataclasses import dataclass, field, replace
from datetime import UTC, datetime
from zoneinfo import ZoneInfo, ZoneInfoNotFoundError

from dotenv import load_dotenv

from . import __version__
from .transcription_contract import TRANSCRIBABLE_TYPES

# Load environment variables from .env file if it exists
load_dotenv()

logger = logging.getLogger(__name__)

# Event names of the outbound webhook. They live here and not in event_webhook.py
# because the viewer image ships this module without that one.
# message_new is opt-in: a deployment that names no events must not start
# sending every message it receives.
DEFAULT_EVENTS = frozenset({"message_edited", "message_deleted"})
VALID_EVENTS = DEFAULT_EVENTS | {"message_new"}

# Automatic transcription (docs/TRANSCRIPTION.md). TRANSCRIPTION_TYPES is what
# the drain transcribes ahead of time: voice messages by default, like the
# official apps. Any media with sound can be named, and any of it can still be
# transcribed one file at a time from its bubble.
TRANSCRIPTION_DEFAULT_TYPES = frozenset({"voice"})
TRANSCRIPTION_VALID_TYPES = TRANSCRIBABLE_TYPES
TRANSCRIPTION_PRESETS = frozenset({"lite", "fast", "best", "fusion", "auto"})
# TRANSCRIPTION_PROVIDER: auto asks the server (akou's job path or the OpenAI
# endpoint), akou insists on the job path, openai skips the question, and
# every other name is a module in telegram_archive/transcription_providers/. Adding a
# provider is that module and its name here.
TRANSCRIPTION_PROVIDERS = frozenset({"auto", "akou", "openai", "deepgram", "assemblyai", "elevenlabs"})
TRANSCRIPTION_SECRET_PREFIX = "whsec_"


def _parse_bool(value: str | None, default: bool = False, *, name: str | None = None) -> bool:
    """Parse a boolean-like environment variable value."""
    if value is None or value == "":
        return default

    normalized = value.strip().lower()
    if normalized in {"1", "true", "yes", "on"}:
        return True
    if normalized in {"0", "false", "no", "off"}:
        return False

    label = f" for {name}" if name else ""
    raise ValueError(f"Invalid boolean value{label}: {value}")


def _parse_bool_env(name: str, default: bool) -> bool:
    """One boolean vocabulary for EVERY flag: 1/true/yes/on and 0/false/no/off.

    The alternative this replaces — ``.lower() == "true"`` — silently read
    DOWNLOAD_MEDIA=1 or ENABLE_LISTENER=yes as False, degrading capture with
    nothing in the log; and a typo now names the variable instead of making
    the user guess which of the flags carried it.
    """
    return _parse_bool(os.getenv(name), default, name=name)


def _parse_int_env(name: str, default: int) -> int:
    """os.getenv(name) as an int that FAILS BY NAME.

    A bare int() crash reads "invalid literal for int() with base 10" and the
    user has to guess which of ~20 numeric variables carried the typo. Empty
    or unset falls back to the default — compose's ``${VAR:-}`` idiom injects
    empty strings for unset variables, and a blank must mean "use the default",
    not a crash.
    """
    raw = os.getenv(name)
    if raw is None or not raw.strip():
        return default
    try:
        return int(raw.strip())
    except ValueError:
        raise ValueError(f"{name} must be an integer") from None


def _is_http_url(raw: str) -> bool:
    """An http:// or https:// URL with a hostname. A malformed one, such as an
    unclosed IPv6 bracket that makes urlparse raise, is simply not one."""
    try:
        parsed = urllib.parse.urlparse(raw)
        return parsed.scheme in {"http", "https"} and bool(parsed.hostname)
    except ValueError:
        return False


def sync_deletions_edits_window(config) -> float:
    """SYNC_DELETIONS_EDITS_DAYS of ``config``, or 0 when it holds no number.

    0 means the sync re-reads every stored message. Test doubles built on
    MagicMock answer any attribute with a mock, which must read as 0. A window
    reaching back past year 1 covers every message anyway and would overflow
    ``now - timedelta(days=...)``, so it reads as 0 too.
    """
    days = getattr(config, "sync_deletions_edits_days", 0)
    if isinstance(days, bool) or not isinstance(days, (int, float)):
        return 0.0
    days = max(0.0, float(days))
    if days >= (datetime.now(UTC).replace(tzinfo=None) - datetime.min).days:
        return 0.0
    return days


def sync_deletions_edits_older_budget(config) -> int:
    """How many older messages the rotating full pass re-checks per run, or 0 when off.

    SYNC_DELETIONS_EDITS_OLDER_PER_RUN (#641) only means something with
    SYNC_DELETIONS_EDITS on and SYNC_DELETIONS_EDITS_DAYS above 0: with no window
    every run already re-reads every message. Test doubles built on MagicMock
    answer any attribute with a mock, which must read as 0, so a mock config
    keeps today's behaviour.
    """
    if getattr(config, "sync_deletions_edits", False) is not True:
        return 0
    if sync_deletions_edits_window(config) <= 0:
        return 0
    budget = getattr(config, "sync_deletions_edits_older_per_run", 0)
    if isinstance(budget, bool) or not isinstance(budget, int):
        return 0
    return max(0, budget)


def _parse_float_env(name: str, default: float) -> float:
    """os.getenv(name) as a finite float that FAILS BY NAME.

    Same contract as _parse_int_env; "nan"/"inf" parse as real floats but no
    knob here means anything sensible by them, so they fail by name too
    instead of poisoning a max()/min() clamp downstream.
    """
    raw = os.getenv(name)
    if raw is None or not raw.strip():
        return default
    try:
        value = float(raw.strip())
    except ValueError:
        raise ValueError(f"{name} must be a number") from None
    if not math.isfinite(value):
        raise ValueError(f"{name} must be a finite number")
    return value


def build_telegram_proxy_from_env() -> dict | None:
    """Build Telethon proxy configuration from environment variables."""
    proxy_type = os.getenv("TELEGRAM_PROXY_TYPE", "").strip().lower()
    proxy_addr = os.getenv("TELEGRAM_PROXY_ADDR", "").strip()
    proxy_port = os.getenv("TELEGRAM_PROXY_PORT", "").strip()
    proxy_username = os.getenv("TELEGRAM_PROXY_USERNAME", "").strip()
    proxy_password = os.getenv("TELEGRAM_PROXY_PASSWORD", "").strip()
    proxy_secret = os.getenv("TELEGRAM_PROXY_SECRET", "").strip()
    proxy_rdns = os.getenv("TELEGRAM_PROXY_RDNS", "").strip()

    # ``rdns`` is a modifier of an already-requested proxy, never an enabler on
    # its own — so it is intentionally excluded from this presence gate. The
    # stock docker-compose injects ``TELEGRAM_PROXY_RDNS=false`` by default; if
    # it were part of the gate, that literal "false" string (truthy in Python)
    # would make every default install think a proxy was half-configured and
    # raise the "incomplete proxy configuration" error (issue #193).
    has_proxy_config = any([proxy_type, proxy_addr, proxy_port, proxy_username, proxy_password, proxy_secret])
    if not has_proxy_config:
        return None

    missing_fields = []
    if not proxy_type:
        missing_fields.append("TELEGRAM_PROXY_TYPE")
    if not proxy_addr:
        missing_fields.append("TELEGRAM_PROXY_ADDR")
    if not proxy_port:
        missing_fields.append("TELEGRAM_PROXY_PORT")
    if missing_fields:
        missing = ", ".join(missing_fields)
        raise ValueError(f"Telegram proxy configuration is incomplete. Missing required settings: {missing}")

    if proxy_type not in {"socks5", "mtproxy"}:
        raise ValueError("TELEGRAM_PROXY_TYPE must be 'socks5' or 'mtproxy'")

    try:
        parsed_port = int(proxy_port)
    except ValueError as e:
        raise ValueError(f"TELEGRAM_PROXY_PORT must be a valid integer: {e}") from e

    if not 1 <= parsed_port <= 65535:
        raise ValueError(f"TELEGRAM_PROXY_PORT must be between 1 and 65535, got {parsed_port}")

    try:
        parsed_rdns = _parse_bool(proxy_rdns, default=False, name="TELEGRAM_PROXY_RDNS")
    except ValueError as e:
        raise ValueError(f"TELEGRAM_PROXY_RDNS must be a boolean value: {e}") from e

    if proxy_type == "mtproxy":
        if not proxy_secret:
            raise ValueError("TELEGRAM_PROXY_SECRET is required for MTProxy")
        if proxy_username or proxy_password:
            raise ValueError("TELEGRAM_PROXY_USERNAME and TELEGRAM_PROXY_PASSWORD are invalid for MTProxy")
        if parsed_rdns:
            raise ValueError("TELEGRAM_PROXY_RDNS must be false for MTProxy")
        # Telethon accepts more forms than it handles: it drops the domain of a
        # FakeTLS ``ee`` secret, keeps an uppercase ``DD`` as key bytes, and
        # fails only at connect for anything that is not 16 bytes. Check the
        # format here, never echoing the value, and keep the bare 16-byte key.
        secret = proxy_secret.lower()
        if len(secret) > 32 and secret.startswith("ee"):
            raise ValueError("TELEGRAM_PROXY_SECRET: FakeTLS (ee) secrets are not supported")
        if not re.fullmatch(r"(dd)?[0-9a-f]{32}", secret):
            raise ValueError("TELEGRAM_PROXY_SECRET must be 32 hexadecimal characters, optionally prefixed with dd")
        return {"proxy_type": "mtproxy", "addr": proxy_addr, "port": parsed_port, "secret": secret[-32:]}

    if proxy_secret:
        raise ValueError("TELEGRAM_PROXY_SECRET is invalid for SOCKS5")

    if bool(proxy_username) != bool(proxy_password):
        raise ValueError(
            "TELEGRAM_PROXY_USERNAME and TELEGRAM_PROXY_PASSWORD must both be set together for SOCKS5 auth"
        )

    proxy = {
        "proxy_type": proxy_type,
        "addr": proxy_addr,
        "port": parsed_port,
        "rdns": parsed_rdns,
    }
    if proxy_username:
        proxy["username"] = proxy_username
    if proxy_password:
        proxy["password"] = proxy_password

    return proxy


def _telegram_proxy_client_kwargs(proxy: dict | None) -> dict:
    """Translate the validated proxy into Telethon kwargs without importing Telethon in the viewer."""
    if proxy is None:
        return {}
    if proxy["proxy_type"] == "mtproxy":
        from telethon.network.connection.tcpmtproxy import ConnectionTcpMTProxyRandomizedIntermediate

        # Telethon strips a leading "dd" or "ee" before decoding. The fixed "dd"
        # makes it strip exactly that, so a key whose own first byte is dd or
        # ee keeps all 16 bytes; the codec is already randomized intermediate.
        return {
            "connection": ConnectionTcpMTProxyRandomizedIntermediate,
            "proxy": (proxy["addr"], proxy["port"], "dd" + proxy["secret"]),
        }
    return {"proxy": dict(proxy)}


# The name this app shows under Telegram's Settings, Devices. Without it
# Telethon reports a generic "PC 64bit", which is hard to tell apart from any
# other client. TELEGRAM_DEVICE_MODEL overrides it per install.
DEFAULT_TELEGRAM_DEVICE_MODEL = "Telegram Archive"


def telegram_device_model_from_env() -> str:
    """TELEGRAM_DEVICE_MODEL, or the default when it is unset or blank."""
    device_model = os.getenv("TELEGRAM_DEVICE_MODEL", "").strip()
    if not device_model:
        return DEFAULT_TELEGRAM_DEVICE_MODEL
    return device_model


def telegram_system_version() -> str:
    """The running OS as "<system> <release>", with the release cut at its first "-".

    Telethon trims its own default the same way, so "6.8.0-45-generic" is sent
    as "6.8.0".
    """
    release = re.sub(r"-.+", "", platform.release())
    system_version = f"{platform.system()} {release}".strip()
    if not system_version:
        return "Unknown"
    return system_version


def telegram_device_kwargs(device_model: str) -> dict:
    """Device identity Telethon sends in initConnection on every connect."""
    return {
        "device_model": device_model,
        "system_version": telegram_system_version(),
        "app_version": __version__,
        "lang_code": "en",
        "system_lang_code": "en",
    }


def build_telegram_client_kwargs() -> dict:
    """Build common Telethon client keyword arguments from environment configuration.

    ``flood_sleep_threshold`` stays 0: media downloads and get_dialogs() calls
    temporarily raise the client threshold via ``absorb_media_floods`` (#232
    for media / MEDIA_FLOOD_SLEEP_THRESHOLD, #295 for dialogs /
    DIALOG_FLOOD_SLEEP_THRESHOLD); everything else keeps 0 so floods stay
    visible in app logs (#124).
    """
    kwargs: dict = {"flood_sleep_threshold": 0, **telegram_device_kwargs(telegram_device_model_from_env())}
    proxy = build_telegram_proxy_from_env()
    kwargs.update(_telegram_proxy_client_kwargs(proxy))
    return kwargs


# The full shape of one indexed account variable (v8.0.0 multi-account).
# Parsing scans the environment for the TG_ACCOUNT_ prefix and then requires
# this exact shape, so a typo'd suffix or index (TG_ACCOUNT_2_APIHASH,
# TG_ACCOUNT_02_API_ID) is a loud startup error instead of a credential
# silently not applying.
_TG_ACCOUNT_CREDENTIAL_SUFFIXES = ("API_ID", "API_HASH", "PHONE_NUMBER", "LABEL", "SESSION_NAME")

# Per-account capture-filter overrides (8.1, #313): the indexed variable wins
# for that account, the global one is the fallback. The indexed include/exclude
# names drop the GLOBAL_ prefix (TG_ACCOUNT_2_INCLUDE_CHAT_IDS overrides
# GLOBAL_INCLUDE_CHAT_IDS / legacy INCLUDE_CHAT_IDS).
_TG_ACCOUNT_FILTER_SUFFIXES = (
    "CHAT_IDS",
    "CHAT_TYPES",
    "INCLUDE_CHAT_IDS",
    "EXCLUDE_CHAT_IDS",
    "PRIVATE_INCLUDE_CHAT_IDS",
    "PRIVATE_EXCLUDE_CHAT_IDS",
    "GROUPS_INCLUDE_CHAT_IDS",
    "GROUPS_EXCLUDE_CHAT_IDS",
    "CHANNELS_INCLUDE_CHAT_IDS",
    "CHANNELS_EXCLUDE_CHAT_IDS",
    "PRIORITY_CHAT_IDS",
    "SKIP_MEDIA_CHAT_IDS",
    "INCLUDE_FOLDER_IDS",
    "PRIVATE_INCLUDE_FOLDER_IDS",
    "GROUPS_INCLUDE_FOLDER_IDS",
    "CHANNELS_INCLUDE_FOLDER_IDS",
)

_TG_ACCOUNT_ENV_RE = re.compile(
    "^TG_ACCOUNT_([1-9]\\d*)_(" + "|".join(_TG_ACCOUNT_CREDENTIAL_SUFFIXES + _TG_ACCOUNT_FILTER_SUFFIXES) + ")$"
)

# The suffixes every account must declare; LABEL and SESSION_NAME are optional.
_TG_ACCOUNT_REQUIRED_SUFFIXES = ("API_ID", "API_HASH", "PHONE_NUMBER")

# Valid CHAT_TYPES tokens, shared by the global and per-account validators.
_VALID_CHAT_TYPES = {"private", "groups", "channels", "bots"}

# Valid DOWNLOAD_MEDIA_TYPES tokens: every type classify_media_type() returns
# that has a file behind it, i.e. its whole vocabulary minus the metadata-only
# kinds. tests/test_media_type_filter.py drives the real classifier over every
# media class it dispatches on and fails if this set drifts from it.
_VALID_MEDIA_TYPES = frozenset(
    {"photo", "video", "video_note", "animation", "voice", "audio", "sticker", "document", "webpage"}
)

# A full ``type/subtype``, the only form DOWNLOAD_DOCUMENT_MIME_TYPES accepts.
# Deliberately rejects a wildcard (``image/*``) and a bare extension (``pdf``):
# the whitelist compares by exact string, so neither is a narrower filter --
# both are filters that match nothing.
_MIME_TYPE_RE = re.compile(r"[a-z0-9][a-z0-9!#$&^_.+-]*/[a-z0-9][a-z0-9!#$&^_.+-]*")


def _normalize_mime_type(value: str) -> str:
    """``type/subtype``, lowercased, with any ``; charset=...`` parameters removed.

    ``Document.mime_type`` is the verbatim string the uploading client sent, so
    it can carry parameters. The whitelist compares by exact string and
    ``mimetypes`` only knows bare types, so one parameter would otherwise
    defeat both arms of the document match at once.
    """
    return value.split(";", 1)[0].strip().lower()


@dataclass(frozen=True)
class AccountConfig:
    """One Telegram account the archiver captures with (v8.0.0 multi-account).

    ``index`` is the 1-based TG_ACCOUNT_<N>_* position — an env-file coordinate
    only. The database row an account's data lives under is resolved from the
    Telegram user id after login, never from this number, so re-ordering the
    indexes never moves data between accounts.

    ``api_id``/``api_hash``/``phone``/``label`` are kept out of the dataclass
    repr: reprs travel into logs and exception text, the phone number is PII
    and the hash is a credential — accounts appear in logs by index or database
    row id only. The credential fields are Optional solely for the synthesized
    zero-config account, which the viewer constructs without credentials;
    indexed accounts always carry a complete, validated triple.
    """

    index: int
    api_id: int | None = field(repr=False)
    api_hash: str | None = field(repr=False)
    phone: str | None = field(repr=False)
    label: str = field(repr=False)
    session_name: str
    session_path: str


# The eleven id-carrying filter fields (chat_types is a vocabulary, not ids).
# Shared by Config and AccountScopedConfig normalization below.
_FILTER_ID_SET_FIELDS = (
    "chat_ids",
    "global_include_ids",
    "global_exclude_ids",
    "private_include_ids",
    "private_exclude_ids",
    "groups_include_ids",
    "groups_exclude_ids",
    "channels_include_ids",
    "channels_exclude_ids",
    "priority_chat_ids",
    "skip_media_chat_ids",
)


def _normalize_id_set_attrs(config_like, existing_ids: set) -> tuple[int, int]:
    """Auto-correct every id-set filter attribute on config_like; counts only."""
    from .message_utils import normalize_configured_chat_ids

    corrected_total = 0
    unresolved_total = 0
    for name in _FILTER_ID_SET_FIELDS:
        current = getattr(config_like, name)
        if not current:
            continue
        normalized, corrected, unresolved = normalize_configured_chat_ids(set(current), existing_ids)
        if corrected:
            setattr(config_like, name, set(normalized))
        corrected_total += corrected
        unresolved_total += unresolved
    return corrected_total, unresolved_total


class FolderIncludeSnapshot:
    """The live membership of one account's *_INCLUDE_FOLDER_IDS folders.

    Mutable on purpose, and shared: every AccountFilters copy of an account keeps
    the same reference (replace() copies it), so every config view built from it
    -- the scheduled backup, gap-fill and the real-time listener -- reads the same
    object. The backup refreshes it once per cycle; a failed refresh leaves the
    last resolved membership in place for all of them.
    """

    __slots__ = ("global_ids", "private_ids", "group_ids", "channel_ids")

    def __init__(self) -> None:
        self.global_ids: frozenset = frozenset()
        self.private_ids: frozenset = frozenset()
        self.group_ids: frozenset = frozenset()
        self.channel_ids: frozenset = frozenset()

    def update(
        self,
        *,
        global_ids: frozenset | set = frozenset(),
        private_ids: frozenset | set = frozenset(),
        group_ids: frozenset | set = frozenset(),
        channel_ids: frozenset | set = frozenset(),
    ) -> None:
        self.global_ids = frozenset(global_ids)
        self.private_ids = frozenset(private_ids)
        self.group_ids = frozenset(group_ids)
        self.channel_ids = frozenset(channel_ids)


@dataclass(frozen=True)
class AccountFilters:
    """The effective capture-filter set one account sweeps and listens with (8.1, #313).

    Resolved once at startup from the global filter variables plus any
    TG_ACCOUNT_<N>_<FILTER> overrides: the indexed variable wins for that
    account, the global one is the fallback, so a single-account install with
    no overrides behaves byte-identically to 8.0. An EMPTY indexed value
    inherits (docker-compose's ${VAR:-} idiom injects empty strings, and
    silently clearing a whitelist would widen capture); the literal token
    ``none`` is the explicit-empty override.

    The decision methods mirror Config.should_backup_chat/_type exactly —
    tests assert the two stay equivalent for an override-free account.
    """

    chat_ids: frozenset
    chat_types: tuple
    global_include_ids: frozenset
    global_exclude_ids: frozenset
    private_include_ids: frozenset
    private_exclude_ids: frozenset
    groups_include_ids: frozenset
    groups_exclude_ids: frozenset
    channels_include_ids: frozenset
    channels_exclude_ids: frozenset
    priority_chat_ids: frozenset
    skip_media_chat_ids: frozenset
    # Static, env-resolved folder ids (v8.11.0). Configuring one turns that scope
    # into an allow-list, exactly like the matching *_include_ids.
    global_include_folder_ids: frozenset = frozenset()
    private_include_folder_ids: frozenset = frozenset()
    groups_include_folder_ids: frozenset = frozenset()
    channels_include_folder_ids: frozenset = frozenset()
    # The live membership of those folders: one shared, mutable object per
    # account (see FolderIncludeSnapshot), so a refresh reaches every view.
    folder_snapshot: FolderIncludeSnapshot = field(default_factory=FolderIncludeSnapshot, compare=False, repr=False)

    @property
    def global_include_folder_chat_ids(self) -> frozenset:
        return self.folder_snapshot.global_ids

    @property
    def private_include_folder_chat_ids(self) -> frozenset:
        return self.folder_snapshot.private_ids

    @property
    def groups_include_folder_chat_ids(self) -> frozenset:
        return self.folder_snapshot.group_ids

    @property
    def channels_include_folder_chat_ids(self) -> frozenset:
        return self.folder_snapshot.channel_ids

    @property
    def whitelist_mode(self) -> bool:
        """CHAT_IDS takes absolute priority when non-empty, per-account."""
        return len(self.chat_ids) > 0

    @property
    def has_folder_include_filters(self) -> bool:
        return bool(
            self.global_include_folder_ids
            or self.private_include_folder_ids
            or self.groups_include_folder_ids
            or self.channels_include_folder_ids
        )

    def should_backup_chat_type(self, is_user: bool, is_group: bool, is_channel: bool, is_bot: bool = False) -> bool:
        """Type filter for this account; mirrors Config.should_backup_chat_type."""
        if is_bot and "bots" in self.chat_types:
            return True
        if is_user and "private" in self.chat_types:
            return True
        if is_group and "groups" in self.chat_types:
            return True
        if is_channel and "channels" in self.chat_types:
            return True
        return False

    def should_backup_chat(
        self, chat_id: int, is_user: bool, is_group: bool, is_channel: bool, is_bot: bool = False
    ) -> bool:
        """Two-mode capture decision for this account; mirrors Config.should_backup_chat."""
        if self.whitelist_mode:
            return chat_id in self.chat_ids

        if chat_id in self.global_exclude_ids:
            return False

        if (is_user or is_bot) and chat_id in self.private_exclude_ids:
            return False
        if is_group and chat_id in self.groups_exclude_ids:
            return False
        if is_channel and chat_id in self.channels_exclude_ids:
            return False

        if self.global_include_ids or self.global_include_folder_ids:
            return chat_id in self.global_include_ids or chat_id in self.global_include_folder_chat_ids

        if (is_user or is_bot) and (self.private_include_ids or self.private_include_folder_ids):
            return chat_id in self.private_include_ids or chat_id in self.private_include_folder_chat_ids
        if is_group and (self.groups_include_ids or self.groups_include_folder_ids):
            return chat_id in self.groups_include_ids or chat_id in self.groups_include_folder_chat_ids
        if is_channel and (self.channels_include_ids or self.channels_include_folder_ids):
            return chat_id in self.channels_include_ids or chat_id in self.channels_include_folder_chat_ids

        return self.should_backup_chat_type(is_user, is_group, is_channel, is_bot)


class AccountScopedConfig:
    """The config view one account's capture workers hold (8.1, #313).

    Everything delegates to the shared Config except the capture-filter
    surface — the twelve filter attributes plus their decision methods —
    which is overlaid from one account's resolved AccountFilters. Workers
    keep reading ``config.chat_ids`` / ``config.should_backup_chat`` exactly
    as they always have; the per-account semantics live here instead of at
    every consumer call site. Constructed by ``Config.for_account``.
    """

    def __init__(self, base: Config, account_index: int, filters: AccountFilters):
        self._base = base
        self.account_index = account_index
        self.filters = filters
        # Same concrete types the global attributes carry (sets / list), so
        # set algebra and truthiness behave identically downstream.
        self.chat_ids = set(filters.chat_ids)
        self.whitelist_mode = filters.whitelist_mode
        self.chat_types = list(filters.chat_types)
        self.global_include_ids = set(filters.global_include_ids)
        self.global_exclude_ids = set(filters.global_exclude_ids)
        self.private_include_ids = set(filters.private_include_ids)
        self.private_exclude_ids = set(filters.private_exclude_ids)
        self.groups_include_ids = set(filters.groups_include_ids)
        self.groups_exclude_ids = set(filters.groups_exclude_ids)
        self.channels_include_ids = set(filters.channels_include_ids)
        self.channels_exclude_ids = set(filters.channels_exclude_ids)
        self.priority_chat_ids = set(filters.priority_chat_ids)
        self.skip_media_chat_ids = set(filters.skip_media_chat_ids)
        self.global_include_folder_ids = set(filters.global_include_folder_ids)
        self.private_include_folder_ids = set(filters.private_include_folder_ids)
        self.groups_include_folder_ids = set(filters.groups_include_folder_ids)
        self.channels_include_folder_ids = set(filters.channels_include_folder_ids)

    def __getattr__(self, name: str):
        # Only reached for names not set in __init__: everything that is not
        # a capture filter resolves on the shared Config, methods included.
        try:
            base = object.__getattribute__(self, "_base")
        except AttributeError:
            raise AttributeError(name) from None
        return getattr(base, name)

    def should_backup_chat_type(self, is_user: bool, is_group: bool, is_channel: bool, is_bot: bool = False) -> bool:
        return self.filters.should_backup_chat_type(is_user, is_group, is_channel, is_bot)

    def should_backup_chat(
        self, chat_id: int, is_user: bool, is_group: bool, is_channel: bool, is_bot: bool = False
    ) -> bool:
        return self.filters.should_backup_chat(chat_id, is_user, is_group, is_channel, is_bot)

    def should_download_media_for_chat(self, chat_id: int) -> bool:
        """Mirrors Config.should_download_media_for_chat against this account's list."""
        if not self._base.download_media:
            return False
        return chat_id not in self.filters.skip_media_chat_ids

    @property
    def has_folder_include_filters(self) -> bool:
        return self.filters.has_folder_include_filters

    # Live-resolved folder membership. Properties, not __init__-copied attributes
    # like the static filter sets above: it lives in the account's shared
    # FolderIncludeSnapshot and changes after this view is built.
    @property
    def global_include_folder_chat_ids(self) -> frozenset:
        return self.filters.global_include_folder_chat_ids

    @property
    def private_include_folder_chat_ids(self) -> frozenset:
        return self.filters.private_include_folder_chat_ids

    @property
    def groups_include_folder_chat_ids(self) -> frozenset:
        return self.filters.groups_include_folder_chat_ids

    @property
    def channels_include_folder_chat_ids(self) -> frozenset:
        return self.filters.channels_include_folder_chat_ids

    def update_folder_resolved_chat_ids(
        self,
        *,
        global_ids: frozenset | set = frozenset(),
        private_ids: frozenset | set = frozenset(),
        group_ids: frozenset | set = frozenset(),
        channel_ids: frozenset | set = frozenset(),
    ) -> None:
        """Replace this account's live folder membership, for every view of the account.

        Updates the shared FolderIncludeSnapshot, not this view's own filters, so
        the listener and gap-fill views built from the same startup filters see
        the refresh too, and a later failed refresh leaves it in place for all.
        """
        self.filters.folder_snapshot.update(
            global_ids=global_ids, private_ids=private_ids, group_ids=group_ids, channel_ids=channel_ids
        )

    def normalize_filter_ids(self, existing_ids: set) -> tuple[int, int]:
        """Auto-correct this account's filter ids against its archived chats.

        The viewer's _normalize_display_chat_ids twin for the capture side: a
        bare id copied without the -100 marked prefix otherwise silently
        matches nothing — for exclude/skip lists that is the dangerous
        direction, capture continuing while startup logs confirm the intent.
        Rewrites both surfaces workers read — the mutable set attributes AND
        the frozen per-account decision filters — plus the shared
        SKIP_TOPIC_IDS keys on the base config. Returns (corrected,
        unresolved) counts; ids are never logged.
        """
        corrected, unresolved = _normalize_id_set_attrs(self, existing_ids)
        if corrected:
            self.whitelist_mode = len(self.chat_ids) > 0
            self.filters = replace(
                self.filters,
                **{name: frozenset(getattr(self, name)) for name in _FILTER_ID_SET_FIELDS},
            )
        topic_corrected, topic_unresolved = self._base._normalize_skip_topic_keys(existing_ids)
        return corrected + topic_corrected, unresolved + topic_unresolved


class Config:
    """Configuration settings loaded from environment variables."""

    def __init__(self):
        """Initialize configuration from environment variables."""
        # Telegram API credentials (optional for viewer, required for backup)
        # A non-numeric value (most reachably .env.example's your_api_id_here
        # placeholder) used to crash as a bare "invalid literal for int()"
        # BEFORE validate_credentials could say anything useful.
        raw_api_id = (os.getenv("TELEGRAM_API_ID") or "").strip()
        if raw_api_id:
            # try/except rather than isdigit(): Unicode digits like "²" pass
            # isdigit() but still crash int(), and the whole point is that NO
            # value reaches a bare "invalid literal" crash.
            try:
                self.api_id = int(raw_api_id)
            except ValueError:
                raise ValueError(
                    "TELEGRAM_API_ID must be the numeric API ID from https://my.telegram.org/apps "
                    "(it looks like a placeholder or typo is still in place)"
                ) from None
        else:
            self.api_id = None
        self.api_hash = os.getenv("TELEGRAM_API_HASH")
        self.phone = os.getenv("TELEGRAM_PHONE")

        # Backup options
        self.backup_path = os.path.abspath(os.getenv("BACKUP_PATH", "/data/backups"))
        self.download_media = _parse_bool_env("DOWNLOAD_MEDIA", True)
        self.max_media_size_mb = _parse_int_env("MAX_MEDIA_SIZE_MB", 100)
        # Whitelist of media types worth downloading (classify_media_type
        # vocabulary). Empty/unset keeps the download-everything behavior.
        self.download_media_types = {
            part.strip().lower() for part in os.environ.get("DOWNLOAD_MEDIA_TYPES", "").split(",") if part.strip()
        }
        self._validate_media_types()
        # Narrow the "document" type to specific MIME types: exact match, or a
        # filename extension derived from the configured MIMEs for mislabeled
        # files (e.g. application/octet-stream carrying a .pdf name).
        # Empty/unset keeps every document allowed by DOWNLOAD_MEDIA_TYPES.
        _raw_document_mime_types = [
            part.strip() for part in os.environ.get("DOWNLOAD_DOCUMENT_MIME_TYPES", "").split(",") if part.strip()
        ]
        self._validate_document_mime_types(_raw_document_mime_types)
        self.download_document_mime_types = {_normalize_mime_type(raw) for raw in _raw_document_mime_types}
        # mimetypes reads the HOST's MIME database, and the slim runtime image
        # carries only part of one, so a configured type it does not know
        # silently loses its extension fallback. Compute once and say which
        # types lost it, rather than leaving the operator to guess why a
        # mislabeled application/octet-stream named report.rtf stopped passing.
        _extensions_by_mime = {mime: mimetypes.guess_all_extensions(mime) for mime in self.download_document_mime_types}
        self.download_document_mime_extensions = {
            ext.lower() for extensions in _extensions_by_mime.values() for ext in extensions
        }
        _mimes_without_extension = sorted(mime for mime, exts in _extensions_by_mime.items() if not exts)
        if _mimes_without_extension:
            # WARNING, not debug: Config is built before setup_logging, so only
            # WARNING and above reach stderr from here (#445).
            logger.warning(
                f"No filename extension is known for {_mimes_without_extension}; documents carrying one of "
                "these types are matched by their declared MIME type only"
            )
        # One extra full-info request per chat per run (the dialog entity has no "about").
        self.download_chat_description = _parse_bool_env("DOWNLOAD_CHAT_DESCRIPTION", False)
        # Viewer: the info panel's Open buttons exist only when the operator wrote
        # the command behind them (native runs; a container has no desktop).
        self.media_open_cmd = os.getenv("MEDIA_OPEN_CMD", "").strip()
        self.media_open_path_cmd = os.getenv("MEDIA_OPEN_PATH_CMD", "").strip()
        # Timeout for media downloads (seconds). 0 disables the timeout.
        self.download_timeout_seconds = _parse_int_env("DOWNLOAD_TIMEOUT_SECONDS", 3600)
        # Absorb short mid-download FloodWaits (up to this many seconds) so the
        # chunk stream resumes in place instead of restarting from byte 0;
        # 0 = pre-7.27 raise-immediately behavior (#232).
        self.media_flood_sleep_threshold = _parse_int_env("MEDIA_FLOOD_SLEEP_THRESHOLD", 60)
        # Absorb short FloodWaits (up to this many seconds) during get_dialogs()'s
        # internal pagination so Telethon sleeps and resumes the SAME page instead
        # of the whole call aborting and call_with_flood_retry restarting from
        # page 1. Without this, an account with enough dialogs to reliably trip a
        # page's FloodWait can never finish an initial (non-whitelist) backup: the
        # restart re-walks the same successful early pages and re-trips the same
        # later page every time, regardless of retry count or schedule spacing.
        # 0 = raise-immediately behavior (#295).
        self.dialog_flood_sleep_threshold = _parse_int_env("DIALOG_FLOOD_SLEEP_THRESHOLD", 60)
        # Max usable filename-component length in BYTES for the media store. Default 143
        # keeps names writable on Synology/eCryptfs encrypted shares (whose filename-
        # encryption overhead caps components at ~143 bytes, not the usual 255); the temp
        # ``.part`` suffix is reserved on top of this. Raise to 255 on plain ext4/xfs/btrfs
        # if you prefer longer decorative names. Only the decorative part is shortened; the
        # file_id prefix (uniqueness) and the extension are always preserved. (#212)
        self.max_filename_bytes = _parse_int_env("MEDIA_MAX_FILENAME_BYTES", 143)
        # Stop re-fetching a media file that keeps failing to download after this many
        # attempts, so a permanently-unwritable file (e.g. an over-limit name on an
        # exotic filesystem, or a revoked file reference) can't tax every backup run
        # forever. (#212)
        self.max_media_download_attempts = _parse_int_env("MEDIA_MAX_DOWNLOAD_ATTEMPTS", 5)

        # =====================================================================
        # PARALLEL CHUNKED DOWNLOADS (issue #183)
        # =====================================================================
        # Split a single large file into chunks fetched concurrently over
        # several MTProto senders to one DC, then reassemble by exact offset.
        # Default OFF: opening N senders looks aggressive to Telegram and
        # multiplies FloodWait exposure, so this is opt-in and only kicks in
        # above a size threshold. Small files and photos stay single-stream.
        self.parallel_download_enabled = _parse_bool_env("PARALLEL_DOWNLOAD_ENABLED", False)
        # Only files at/above this size use the parallel path (smaller files
        # gain nothing and pay pure overhead). Clamped to a sane floor.
        self.parallel_download_min_size_mb = max(1, _parse_int_env("PARALLEL_DOWNLOAD_MIN_SIZE_MB", 20))
        # Concurrent senders per file. Hard-capped well under Telegram's ~20
        # connection cliff to stay safe for an unattended, scheduled tool.
        self.parallel_download_connections = max(2, min(8, _parse_int_env("PARALLEL_DOWNLOAD_CONNECTIONS", 4)))
        # Per-request chunk size in KiB. Must be a 4 KiB multiple that divides
        # 1 MiB and is <= 512 KiB (Telegram getFile constraints); invalid values
        # fall back to the 512 KiB maximum. Peak memory ~= connections * part.
        self.parallel_download_part_size_kb = self._parse_part_size_kb(
            os.getenv("PARALLEL_DOWNLOAD_PART_SIZE_KB", "512")
        )

        # Batch processing configuration
        self.batch_size = _parse_int_env("BATCH_SIZE", 100)
        # How often to checkpoint sync progress (every N batch inserts)
        # Lower = better crash recovery, higher = fewer DB writes
        self.checkpoint_interval = max(1, _parse_int_env("CHECKPOINT_INTERVAL", 1))

        # Database Configuration
        # Timeout for SQLite operations (seconds).
        # Increase this if you experience "database is locked" errors (e.g., on Unraid/slow disks).
        # Default increased to 60s for better resilience with concurrent access (backup + web viewer).
        # DATABASE_TIMEOUT deliberately keeps the never-abort contract of
        # telegram_archive/db/base.py's own parse (#378): the viewer tolerates garbage here,
        # and the backup container must not crash where the viewer shrugs.
        try:
            self.database_timeout = _parse_float_env("DATABASE_TIMEOUT", 60.0)
        except ValueError:
            self.database_timeout = 60.0

        # =====================================================================
        # CHAT FILTERING - Two Modes
        # =====================================================================
        #
        # MODE 1: Whitelist Mode (simple) - set CHAT_IDS
        #   CHAT_IDS=-100id1,-100id2   → Backup ONLY these specific chats
        #   When set, CHAT_TYPES and all INCLUDE/EXCLUDE filters are IGNORED
        #
        # MODE 2: Type-based Mode (default) - use CHAT_TYPES + INCLUDE/EXCLUDE
        #   CHAT_TYPES=private,groups,bots  → Backup all chats of these types
        #   *_INCLUDE_CHAT_IDS         → ALSO include these (additive)
        #   *_EXCLUDE_CHAT_IDS         → Exclude these (takes priority)
        #
        # =====================================================================

        # Whitelist mode: CHAT_IDS takes absolute priority
        # When set, ONLY these chats are backed up - nothing else
        self.chat_ids = self._parse_id_list(os.getenv("CHAT_IDS", ""))
        self.whitelist_mode = len(self.chat_ids) > 0
        # Bounded dialog scan warming the session entity cache when a whitelisted
        # id cannot be resolved (typically a cache-cold DM); 0 disables (#234).
        self.whitelist_resolve_dialog_limit = _parse_int_env("WHITELIST_RESOLVE_DIALOG_LIMIT", 1000)

        # Type-based mode (only used if CHAT_IDS is not set)
        chat_types_env = os.environ.get("CHAT_TYPES")
        if chat_types_env is None:
            # Not set at all, use default (backup all types)
            chat_types_str = "private,groups,channels"
        else:
            # Explicitly set (even if empty string)
            chat_types_str = chat_types_env
        self.chat_types = [ct.strip().lower() for ct in chat_types_str.split(",") if ct.strip()]
        self._validate_chat_types()

        # Granular chat ID filters (only used in type-based mode)
        # Global filters (backward compatibility with old names)
        self.global_include_ids = self._parse_id_list(
            os.getenv("GLOBAL_INCLUDE_CHAT_IDS") or os.getenv("INCLUDE_CHAT_IDS", "")
        )
        self.global_exclude_ids = self._parse_id_list(
            os.getenv("GLOBAL_EXCLUDE_CHAT_IDS") or os.getenv("EXCLUDE_CHAT_IDS", "")
        )

        # Per-type filters
        self.private_include_ids = self._parse_id_list(os.getenv("PRIVATE_INCLUDE_CHAT_IDS", ""))
        self.private_exclude_ids = self._parse_id_list(os.getenv("PRIVATE_EXCLUDE_CHAT_IDS", ""))

        self.groups_include_ids = self._parse_id_list(os.getenv("GROUPS_INCLUDE_CHAT_IDS", ""))
        self.groups_exclude_ids = self._parse_id_list(os.getenv("GROUPS_EXCLUDE_CHAT_IDS", ""))

        self.channels_include_ids = self._parse_id_list(os.getenv("CHANNELS_INCLUDE_CHAT_IDS", ""))
        self.channels_exclude_ids = self._parse_id_list(os.getenv("CHANNELS_EXCLUDE_CHAT_IDS", ""))

        # Delete what the archive already holds for a chat in any *_EXCLUDE_CHAT_IDS
        # list (its rows, media folder and avatars). Off by default: excluding a
        # chat stops capturing it, and what was captured stays unless the
        # operator asks for the removal.
        self.exclude_delete_existing = _parse_bool_env("EXCLUDE_DELETE_EXISTING", False)

        # Folder-based include (v8.11.0): back up whatever a Telegram folder
        # (dialog filter) currently contains, re-checked live every backup cycle
        # so a chat added to the folder in Telegram is picked up on the next run
        # with no config edit or restart. Additive, same tier as the
        # *_INCLUDE_CHAT_IDS lists above - a folder id here does not widen
        # CHAT_TYPES or whitelist mode, it only adds to that type's include set.
        # Only a folder's EXPLICIT chat list (pinned + included peers) is
        # honored; category-flag membership (e.g. a folder built from "all
        # groups" toggles rather than picked chats) can't be evaluated here
        # because that requires already knowing a chat's type/contact status,
        # which for a not-yet-archived chat this filtering pass hasn't fetched
        # yet - list the target chats explicitly in the Telegram folder, or use
        # *_INCLUDE_CHAT_IDS instead. See folder_utils.resolve_include_folder_chat_ids.
        self.global_include_folder_ids = self._parse_id_list(
            os.getenv("GLOBAL_INCLUDE_FOLDER_IDS") or os.getenv("INCLUDE_FOLDER_IDS", "")
        )
        self.private_include_folder_ids = self._parse_id_list(os.getenv("PRIVATE_INCLUDE_FOLDER_IDS", ""))
        self.groups_include_folder_ids = self._parse_id_list(os.getenv("GROUPS_INCLUDE_FOLDER_IDS", ""))
        self.channels_include_folder_ids = self._parse_id_list(os.getenv("CHANNELS_INCLUDE_FOLDER_IDS", ""))

        # Live-resolved membership of the folders above, refreshed once per
        # backup cycle by TelegramBackup._sync_folder_include_filters (empty
        # until then, and left untouched - not cleared - if a cycle's folder
        # fetch fails, so a transient API hiccup doesn't un-back-up a chat mid-run).
        self.global_include_folder_chat_ids: frozenset = frozenset()
        self.private_include_folder_chat_ids: frozenset = frozenset()
        self.groups_include_folder_chat_ids: frozenset = frozenset()
        self.channels_include_folder_chat_ids: frozenset = frozenset()

        # Priority chats - these are processed FIRST in all backup/sync operations
        # Useful for ensuring important chats are always backed up first
        self.priority_chat_ids = self._parse_id_list(os.getenv("PRIORITY_CHAT_IDS", ""))

        # Skip media downloads for specific chats (but still backup message text)
        self.skip_media_chat_ids = self._parse_id_list(os.getenv("SKIP_MEDIA_CHAT_IDS", ""))
        # Delete existing media files and records for chats in skip list (reclaim storage)
        # Off by default: this is an archive, and what it downloaded stays unless
        # the operator asks for the removal (#444).
        self.skip_media_delete_existing = _parse_bool_env("SKIP_MEDIA_DELETE_EXISTING", False)

        # Archive the video file Telegram attaches to a YouTube link preview (#440).
        # Off by default: those files are tens of MB each and duplicate bytes that
        # still live at the URL, which the message keeps either way. The link, its
        # text and the card thumbnail are archived regardless of this flag.
        self.download_youtube_videos = _parse_bool_env("DOWNLOAD_YOUTUBE_VIDEOS", False)
        # ...and delete the ones a previous run already downloaded. Separate flag,
        # default off, because DOWNLOAD_YOUTUBE_VIDEOS defaults to off: tying the
        # delete to it would erase already-archived video on every existing
        # deployment the first time it upgraded, without anyone choosing that.
        self.youtube_videos_delete_existing = _parse_bool_env("YOUTUBE_VIDEOS_DELETE_EXISTING", False)

        # Skip specific topics inside forum supergroups
        # Format: SKIP_TOPIC_IDS=-1001234567890:42,-1001234567890:1337
        # Each entry is chat_id:topic_id — skips that topic but keeps the rest of the chat
        self.skip_topic_ids = self._parse_topic_skip_list(os.getenv("SKIP_TOPIC_IDS", ""))

        # Session configuration
        self.session_name = os.getenv("SESSION_NAME", "telegram_backup")
        self.telegram_proxy = build_telegram_proxy_from_env()
        self.telegram_device_model = telegram_device_model_from_env()

        # Logging
        log_level = os.getenv("LOG_LEVEL", "INFO").upper()
        # Handle common alias: WARN -> WARNING (Python uses WARNING, not WARN)
        if log_level == "WARN":
            log_level = "WARNING"
        self.log_level = getattr(logging, log_level, logging.INFO)
        # Opt-in (#439): name the chat on the two per-chat progress lines. Off by
        # default, and chat ids never appear either way.
        self.log_chat_titles = _parse_bool_env("LOG_CHAT_TITLES", False)

        # Derived paths
        # Store session in a separate directory from backups
        # If BACKUP_PATH is /data/backups, session goes to /data/session
        backup_parent = os.path.dirname(self.backup_path.rstrip("/\\"))
        self.session_dir = os.path.abspath(os.getenv("SESSION_DIR", os.path.join(backup_parent, "session")))
        self.session_path = os.path.join(self.session_dir, self.session_name)

        # Multi-account declaration (v8.0.0). Parsed after the legacy session
        # settings because account 1 inherits their resolution: with no
        # TG_ACCOUNT_* variable set, exactly one account is synthesized from
        # the legacy TELEGRAM_* variables with the same session file, so a 7.x
        # deployment upgrades with zero env changes and zero re-login. When
        # TG_ACCOUNT_* variables are present, they win over the legacy triple.
        self.accounts, self._indexed_accounts = self._parse_accounts()
        self.account_filters = self._resolve_account_filters()

        # Database path configuration
        # Default: inside backup_path
        # Can be overridden by DATABASE_PATH (full path) or DATABASE_DIR (directory)
        db_path_env = os.getenv("DATABASE_PATH")
        db_dir_env = os.getenv("DATABASE_DIR")

        if db_path_env:
            self.database_path = os.path.abspath(db_path_env)
        elif db_dir_env:
            self.database_path = os.path.abspath(os.path.join(db_dir_env, "telegram_backup.db"))
        else:
            db_path_v3 = os.getenv("DB_PATH")
            if db_path_v3:
                self.database_path = os.path.abspath(db_path_v3)
            else:
                self.database_path = os.path.join(self.backup_path, "telegram_backup.db")

        self.media_path = os.path.join(self.backup_path, "media")

        # Ensure directories exist
        self._ensure_directories()

        # Sync options for exact Telegram mirroring (WARNING: expensive operation)
        # When enabled, checks all backed up messages for deletions/edits on Telegram
        self.sync_deletions_edits = _parse_bool_env("SYNC_DELETIONS_EDITS", False)

        # SYNC_DELETIONS_EDITS_DAYS: limit that sync to messages posted in the last N
        # days (#608). Telegram answers about 300 ids per 30 s by id, so a sweep of
        # millions of messages takes days. 0 (default) re-reads every stored message.
        self.sync_deletions_edits_days: float = max(0.0, _parse_float_env("SYNC_DELETIONS_EDITS_DAYS", 0.0))

        # SYNC_DELETIONS_EDITS_OLDER_PER_RUN: with a window set, also re-check up to
        # this many OLDER messages per run, rotating over the chats whose last full
        # pass is oldest (#641). 0 (default) leaves older messages to a run with
        # SYNC_DELETIONS_EDITS_DAYS=0, as before.
        self.sync_deletions_edits_older_per_run: int = max(0, _parse_int_env("SYNC_DELETIONS_EDITS_OLDER_PER_RUN", 0))

        # Media verification mode
        # When enabled, checks all media files on disk and re-downloads missing/corrupted ones
        # Useful for recovering from interrupted backups or deleted media files
        self.verify_media = _parse_bool_env("VERIFY_MEDIA", False)

        # Gap-fill mode: detect and recover skipped messages
        # When enabled, runs after each scheduled backup to find and fill gaps
        # in message ID sequences caused by API errors or interruptions
        self.fill_gaps = _parse_bool_env("FILL_GAPS", False)
        self.gap_threshold = _parse_int_env("GAP_THRESHOLD", 50)

        # Real-time listener (default ON since 9.2.0): new messages, their
        # media, edits, chat actions and reactions are saved as they happen.
        # The scheduled full pass below stays as a daily reconciliation.
        self.enable_listener = _parse_bool_env("ENABLE_LISTENER", True)

        # Backup schedule (cron format, process-local time, i.e. TZ). With the
        # listener on, the full pass only reconciles what the listener cannot
        # see (updates Telegram no longer replays after a long disconnect,
        # reactions made from another device, chats joined while the backup was
        # down, gap fill, the reaction re-sweep), so once a day is enough. With
        # the listener off the pass is the only capture, so it keeps the old
        # 6-hour default. An empty SCHEDULE falls back to the default too.
        self.schedule = os.getenv("SCHEDULE") or ("0 3 * * *" if self.enable_listener else "0 */6 * * *")

        # Listener granular controls (only apply when ENABLE_LISTENER=true)
        # LISTEN_EDITS: Apply text edits to backed up messages (safe, just updates text)
        self.listen_edits = _parse_bool_env("LISTEN_EDITS", True)

        # LISTEN_DELETIONS: Handle deletion events from Telegram.
        # DEFAULT FALSE preserves archive data by ignoring deletion events.
        self.listen_deletions = _parse_bool_env("LISTEN_DELETIONS", False)
        # DELETION_MODE controls what happens when deletion handling is enabled:
        # - soft (default): keep archived messages and mark them deleted
        # - hard: opt-in mirror behavior; remove archived message records
        self.deletion_mode = os.getenv("DELETION_MODE", "soft").strip().lower()
        if self.deletion_mode not in {"hard", "soft"}:
            raise ValueError("DELETION_MODE must be either 'hard' or 'soft'")

        # LISTEN_NEW_MESSAGES: Save new messages to backup in real-time
        # When enabled, new messages are saved immediately instead of waiting for scheduled backup
        # This provides true real-time backup but may increase API usage
        self.listen_new_messages = _parse_bool_env("LISTEN_NEW_MESSAGES", True)

        # LISTEN_NEW_MESSAGES_MEDIA: Also download media in real-time (not just text).
        # When enabled (default), media is downloaded as the message arrives.
        # When disabled, the media row waits for the next scheduled full pass.
        self.listen_new_messages_media = _parse_bool_env("LISTEN_NEW_MESSAGES_MEDIA", True)

        # LISTEN_CHAT_ACTIONS: Track chat photo changes, member joins/leaves, title changes
        # When enabled, updates to chat metadata are captured in real-time
        self.listen_chat_actions = _parse_bool_env("LISTEN_CHAT_ACTIONS", True)

        # LISTEN_REACTIONS: Capture message reactions in real-time (#219).
        # DEFAULT TRUE since 9.2.0. Reaction push is best-effort on a user client
        # (reactions made from another device are not pushed reliably), bursts on
        # popular messages are coalesced by REACTION_DEBOUNCE_SECONDS, and it
        # captures aggregate per-emoji counts only. The scheduled full pass
        # still reconciles reactions either way.
        self.listen_reactions = _parse_bool_env("LISTEN_REACTIONS", True)

        # REACTION_DEBOUNCE_SECONDS: coalesce a burst of reaction updates for the same
        # message into one reconcile/broadcast. Each update carries the full current
        # snapshot, so keeping only the latest within the window is loss-free.
        self.reaction_debounce_seconds = max(0.1, _parse_float_env("REACTION_DEBOUNCE_SECONDS", 1.5))

        # REACTION_RESWEEP_DAYS: bounded reaction re-sweep window (#221). Telegram does
        # not reliably push reaction updates for the archive account's OWN reactions
        # (made from another device) to this session, and the scheduled sweep only
        # revisits messages inside its incremental window. When >0, each scheduled
        # sweep re-checks the last N days of messages per chat and reconciles their
        # current aggregate. DEFAULT 0 (disabled) — opt-in, small extra API cost.
        self.reaction_resweep_days: float = max(0.0, _parse_float_env("REACTION_RESWEEP_DAYS", 0.0))

        # REACTION_RESWEEP_MAX_PER_CHAT: cap on messages re-checked per chat per sweep
        # (fetched newest-first in batches of 100 → ceil(cap/100) requests/chat/sweep).
        self.reaction_resweep_max_per_chat: int = max(1, _parse_int_env("REACTION_RESWEEP_MAX_PER_CHAT", 500))

        # REACTION_RESWEEP_BATCH_DELAY_SECONDS: minimum spacing between the re-sweep's
        # batched API requests, measured ACROSS chats (#224 — getMessagesReactions has
        # a burst-rate flood limit accumulated per account+method, so per-chat caps
        # cannot express it). Smooths bursts; it is deliberately NOT sized to prevent
        # floods under sustained load (that would need ~15s/request) — the re-sweep
        # additionally defers the rest of a run on its first FloodWait and resumes
        # where it left off on the next scheduled sweep. 0 disables the spacing.
        self.reaction_resweep_batch_delay_seconds: float = max(
            0.0, _parse_float_env("REACTION_RESWEEP_BATCH_DELAY_SECONDS", 2.0)
        )

        # =====================================================================
        # OUTBOUND EVENT WEBHOOK (issue #336)
        # =====================================================================
        # Fires an HTTP request when the real-time listener applies a message
        # edit or deletion, or (opt-in) archives a new one.
        # Validation rule: the webhook is a side-channel, so
        # a misconfigured EVENT_WEBHOOK_* value logs ONE warning naming the
        # variable and the expected format (never echoing the value — the URL
        # is a capability secret) and force-disables the webhook; the archiver
        # never aborts for it. The sole exception is the master bool, which
        # follows the repo-wide _parse_bool_env vocabulary (raises on garbage).
        self.event_webhook_enabled = _parse_bool_env("EVENT_WEBHOOK_ENABLED", False)
        self.event_webhook_url = os.getenv("EVENT_WEBHOOK_URL", "").strip()
        self.event_webhook_method = os.getenv("EVENT_WEBHOOK_METHOD", "POST").strip().upper()
        self.event_webhook_headers: dict[str, str] = {}
        self.event_webhook_events: set[str] = set(DEFAULT_EVENTS)
        self.event_webhook_chat_ids: set[int] = set()
        self.event_webhook_body_template = os.getenv("EVENT_WEBHOOK_BODY_TEMPLATE", "")
        if self.event_webhook_enabled:
            self._validate_event_webhook()

        # =====================================================================
        # AUTOMATIC VOICE TRANSCRIPTION (docs/TRANSCRIPTION.md)
        # =====================================================================
        # On by default so that the day a server is configured everything
        # already archived gets transcribed. An empty URL with the feature on
        # is the "no server configured" state: the drain returns at once and
        # the viewer shows a one-line nudge. The key and the webhook secret
        # are secrets and never reach a log line. Validation follows the
        # event webhook rule: one warning naming the variable, never the
        # value, and the feature degrades instead of aborting the archiver.
        self.transcription_enabled = _parse_bool_env("TRANSCRIPTION_ENABLED", True)
        self.transcription_url = os.getenv("TRANSCRIPTION_URL", "").strip()
        self.transcription_api_key = os.getenv("TRANSCRIPTION_API_KEY", "").strip()
        self.transcription_preset = os.getenv("TRANSCRIPTION_PRESET", "auto").strip().lower() or "auto"
        self.transcription_provider = os.getenv("TRANSCRIPTION_PROVIDER", "auto").strip().lower() or "auto"
        # The model name for the OpenAI endpoint and the native providers; empty
        # means the provider's default (whisper-1 on the OpenAI endpoint).
        self.transcription_model = os.getenv("TRANSCRIPTION_MODEL", "").strip()
        # Words the server should expect (names, jargon), sent as the OpenAI
        # endpoint's ``prompt``.
        self.transcription_hotwords = [
            word.strip() for word in os.getenv("TRANSCRIPTION_HOTWORDS", "").split(",") if word.strip()
        ]
        self.transcription_types: set[str] = set(TRANSCRIPTION_DEFAULT_TYPES)
        self.transcription_max_seconds = 1800
        self.transcription_max_upload_mb = 500
        self.transcription_max_upload_mb_set = False
        self.transcription_language = os.getenv("TRANSCRIPTION_LANGUAGE", "").strip()
        # Ask akou's job path to label speakers; the OpenAI endpoint has no such field.
        self.transcription_diarize = _parse_bool_env("TRANSCRIPTION_DIARIZE", False)
        self.transcription_callback_url = os.getenv("TRANSCRIPTION_CALLBACK_URL", "").strip()
        self.transcription_webhook_secret = os.getenv("TRANSCRIPTION_WEBHOOK_SECRET", "").strip()
        self.transcription_backfill_per_run = 50
        # Minutes between the drains `schedule` runs on its own, besides the one
        # at the end of each backup run. 0 or less leaves only that one. Read by
        # the backup only.
        self.transcription_drain_interval_minutes = 15
        # The viewer's transcript button, which ALLOW_ANONYMOUS_VIEWER opens to
        # anyone: presses per client per ten minutes, and how many pressed
        # rows may wait for the backup before a press from anyone but the
        # master is refused. 0 or less turns a limit off.
        self.transcription_ask_rate_limit = 30
        self.transcription_ask_max_open = 50
        # Chats whose media the drain sends first, in this order, in every
        # account. A list, not a set: the order is the point.
        self.transcription_priority_chat_ids: list[int] = []
        if self.transcription_enabled:
            # Parsed only when on: a typo in a setting of a feature the
            # operator turned off must not stop the archiver.
            self.transcription_max_seconds = _parse_int_env("TRANSCRIPTION_MAX_SECONDS", 1800)
            self.transcription_max_upload_mb = _parse_int_env("TRANSCRIPTION_MAX_UPLOAD_MB", 500)
            # Unset, TRANSCRIPTION_PROVIDER=openai caps uploads at 25 MB instead.
            self.transcription_max_upload_mb_set = bool(os.getenv("TRANSCRIPTION_MAX_UPLOAD_MB", "").strip())
            self.transcription_backfill_per_run = max(1, _parse_int_env("TRANSCRIPTION_BACKFILL_PER_RUN", 50))
            self.transcription_drain_interval_minutes = max(
                0, _parse_int_env("TRANSCRIPTION_DRAIN_INTERVAL_MINUTES", 15)
            )
            self.transcription_ask_rate_limit = max(0, _parse_int_env("TRANSCRIPTION_ASK_RATE_LIMIT", 30))
            self.transcription_ask_max_open = max(0, _parse_int_env("TRANSCRIPTION_ASK_MAX_OPEN", 50))
            self.transcription_priority_chat_ids = self._parse_ordered_id_list(
                os.getenv("TRANSCRIPTION_PRIORITY_CHAT_IDS", "")
            )
            self._validate_transcription()

        # =====================================================================
        # GROUP → SUPERGROUP MIGRATION FOLLOWING (issue #228)
        # =====================================================================
        # When a basic group is upgraded to a supergroup it is assigned a brand
        # new channel id. Neither the live NewMessage handler nor the ChatAction
        # handler sees the migration service message (Telethon exposes it to
        # neither), so capture of the group silently stops at the old id. The
        # scheduled sweep therefore ALWAYS warns (count-only) when a tracked
        # group has migrated to a supergroup that is not in scope.
        # FOLLOW_CHAT_MIGRATIONS (default OFF) additionally makes the archiver
        # adopt the new supergroup id automatically: it is persisted to the
        # metadata KV and merged into the effective backup + listener scope so
        # capture continues seamlessly without editing GROUPS_INCLUDE_CHAT_IDS.
        self.follow_chat_migrations = _parse_bool_env("FOLLOW_CHAT_MIGRATIONS", False)

        # Note: LISTEN_ALBUMS removed - albums are automatically handled via grouped_id
        # in the NewMessage handler. The viewer groups messages by grouped_id.

        # =====================================================================
        # MEDIA DEDUPLICATION
        # =====================================================================
        # DEDUPLICATE_MEDIA: Use symlinks to avoid storing duplicate files
        # When enabled (default), files shared across multiple chats are stored once
        # in a _shared directory and symlinked from chat directories.
        # Saves significant disk space when same media is shared across chats.
        self.deduplicate_media = _parse_bool_env("DEDUPLICATE_MEDIA", True)

        # =====================================================================
        # MASS OPERATION PROTECTION (rate limiter)
        # =====================================================================
        # Deletions are RATE LIMITED per chat: the first THRESHOLD deletions
        # inside WINDOW are applied immediately (in hard deletion mode,
        # irreversibly), and only the overflow is blocked. Nothing is buffered
        # and nothing already applied is ever rolled back. Edits are never
        # limited: an edit keeps the earlier text and its formatting as a
        # version, and Telegram sends reaction changes
        # as edit events, which must not use up the deletion budget.
        #
        # THRESHOLD: Max deletions applied per chat per window (default: 10)
        # WINDOW: Sliding window for counting deletions (default: 30 seconds)
        #
        # Example: If >10 deletions arrive within 30s, the first 10 are
        # applied and the rest are blocked (counted, logged).
        self.mass_operation_threshold = _parse_int_env("MASS_OPERATION_THRESHOLD", 10)
        self.mass_operation_window_seconds = _parse_int_env("MASS_OPERATION_WINDOW_SECONDS", 30)
        # Non-positive values do not degrade — they invert the protection: a
        # zero/negative window prunes each operation before it is counted (the
        # limiter never fires again), and a non-positive threshold blocks every
        # operation after the first. This knob guards the archive against mass
        # deletion mirroring, so a typo fails loudly (DELETION_MODE convention)
        # instead of silently disarming it.
        if self.mass_operation_threshold < 1:
            raise ValueError("MASS_OPERATION_THRESHOLD must be >= 1")
        if self.mass_operation_window_seconds < 1:
            raise ValueError("MASS_OPERATION_WINDOW_SECONDS must be >= 1")
        # DEPRECATED: parsed for compatibility, consumed by nothing.
        self.mass_operation_buffer_delay = _parse_float_env("MASS_OPERATION_BUFFER_DELAY", 2.0)

        # Display chat IDs - restrict viewer to specific chats only
        # Useful for sharing public channel viewers without exposing other chats
        self.display_chat_ids = self._parse_id_list(os.getenv("DISPLAY_CHAT_IDS", ""))

        # Timezone configuration for viewer display
        # Defaults to Europe/Madrid if not specified. Validated HERE: the
        # stats scheduler builds ZoneInfo(viewer_timezone) inside a retry
        # loop whose catch-all would otherwise log-and-sleep every hour,
        # forever, on a misspelled tz name (the request path already falls
        # back to UTC; the scheduler had no such defence).
        viewer_timezone = os.getenv("VIEWER_TIMEZONE", "Europe/Madrid")
        try:
            ZoneInfo(viewer_timezone)
        except ZoneInfoNotFoundError, ValueError, KeyError:
            logger.warning(f"VIEWER_TIMEZONE {viewer_timezone!r} is not a known timezone; falling back to UTC")
            viewer_timezone = "UTC"
        self.viewer_timezone = viewer_timezone

        # Viewer notifications (internal use, prefer PUSH_NOTIFICATIONS)
        self.enable_notifications = _parse_bool_env("ENABLE_NOTIFICATIONS", False)

        # Push notifications mode: 'off', 'basic', 'full'
        # - off: No notifications
        # - basic: In-browser notifications only (tab must be open)
        # - full: Web Push notifications (work even with browser closed, persistent subscriptions)
        push_mode = os.getenv("PUSH_NOTIFICATIONS", "basic").lower()
        self.push_notifications = push_mode if push_mode in ("off", "basic", "full") else "basic"

        # VAPID keys for Web Push (auto-generated if not provided)
        # Generate your own with: npx web-push generate-vapid-keys
        self.vapid_private_key = os.getenv("VAPID_PRIVATE_KEY", "")
        self.vapid_public_key = os.getenv("VAPID_PUBLIC_KEY", "")
        self.vapid_contact = os.getenv("VAPID_CONTACT", "mailto:admin@example.com")

        # Stats calculation schedule
        # Daily calculation of statistics (chat counts, message counts, etc.)
        # Default: 03:00 (3am) in the configured viewer timezone. Documented
        # as 0-23 and validated here for the same reason as the timezone:
        # now.replace(hour=24) raises inside the scheduler's hourly catch-all.
        stats_hour_raw = os.getenv("STATS_CALCULATION_HOUR", "3")
        try:
            stats_hour = int(stats_hour_raw)
        except ValueError:
            stats_hour = -1
        if not 0 <= stats_hour <= 23:
            logger.warning(f"STATS_CALCULATION_HOUR {stats_hour_raw!r} is not an hour in 0-23; using 3")
            stats_hour = 3
        self.stats_calculation_hour = stats_hour

        # Show stats in viewer UI
        # When disabled, hides the stats dropdown next to "Telegram Archive" title
        # Useful for restricted viewers where you don't want to expose total counts
        self.show_stats = _parse_bool_env("SHOW_STATS", True)

    def log_summary(self) -> None:
        """Log the operator-facing startup summary.

        Kept out of ``__init__`` on purpose (#445): the backup, listener,
        scheduler and CLI entrypoints build the Config before they configure
        logging, so lines emitted during construction had no handler and never
        reached the container log. Call once, after ``setup_logging``.
        """
        logger.info("Configuration loaded successfully")
        logger.debug(f"Backup path: {self.backup_path}")
        logger.debug(f"Download media: {self.download_media}")
        if self.download_media_types:
            logger.debug(f"Download media types: {sorted(self.download_media_types)}")
        if self.download_document_mime_types:
            logger.debug(f"Download document MIME types: {sorted(self.download_document_mime_types)}")

        # Indexed mode announces itself by count only; identifying values
        # (labels, phone numbers) stay out of the log. Zero-config deployments
        # deliberately log nothing new here — their output stays 7.x-identical.
        if self._indexed_accounts:
            logger.info(f"Multi-account: using {len(self.accounts)} configured account(s)")

        # Log filtering mode
        if self.whitelist_mode:
            logger.info(f"Filter mode: WHITELIST - backing up ONLY {len(self.chat_ids)} specific chats")
        else:
            logger.debug("Filter mode: TYPE-BASED")
            logger.debug(f"  Chat types: {self.chat_types}")
        logger.debug(f"Schedule: {self.schedule}")
        if self.sync_deletions_edits:
            days = sync_deletions_edits_window(self)
            if days > 0:
                logger.warning(
                    "SYNC_DELETIONS_EDITS enabled - this will check messages from the last "
                    f"{days:g} days for deletions/edits"
                )
                budget = sync_deletions_edits_older_budget(self)
                if budget > 0:
                    logger.warning(
                        f"SYNC_DELETIONS_EDITS_OLDER_PER_RUN={budget} - each run also re-checks up to {budget} "
                        "older messages, rotating over the chats whose last full pass is oldest"
                    )
            else:
                logger.warning(
                    "SYNC_DELETIONS_EDITS enabled - this will check ALL messages for deletions/edits (expensive!)"
                )
        if self.log_chat_titles:
            logger.warning(
                "LOG_CHAT_TITLES enabled - chat titles will appear in the backup progress log, "
                "and a channel's title and id in the listener's too-long replay warning"
            )
        if self.verify_media:
            logger.info("VERIFY_MEDIA enabled - will check for missing/corrupted media files and re-download them")
        if self.parallel_download_enabled:
            logger.info(
                "PARALLEL_DOWNLOAD enabled - files >=%dMB use %d senders, %dKB chunks (peak mem ~%dKB/file)",
                self.parallel_download_min_size_mb,
                self.parallel_download_connections,
                self.parallel_download_part_size_kb,
                self.parallel_download_connections * self.parallel_download_part_size_kb,
            )
        if self.transcription_enabled:
            # Scheme and host only: the URL may carry a path or query the
            # operator considers private. The key and the secret never appear.
            if self.transcription_url:
                parsed_url = urllib.parse.urlparse(self.transcription_url)
                server = f"{parsed_url.scheme}://{parsed_url.hostname}"
            else:
                server = "no server configured (set TRANSCRIPTION_URL)"
            logger.info(
                f"TRANSCRIPTION enabled - server: {server}, provider: {self.transcription_provider}, "
                f"preset: {self.transcription_preset}, types: {', '.join(sorted(self.transcription_types))}"
            )
        else:
            logger.info("TRANSCRIPTION disabled")
        if self.follow_chat_migrations:
            logger.info(
                "FOLLOW_CHAT_MIGRATIONS enabled - will adopt the new supergroup id after a group→supergroup migration"
            )
        if self.display_chat_ids:
            logger.info(f"Display mode: Viewer restricted to {len(self.display_chat_ids)} chat(s)")
        if self.exclude_delete_existing:
            logger.warning(
                "EXCLUDE_DELETE_EXISTING enabled - archived rows and files of excluded chats will be DELETED"
            )
        elif (
            self.global_exclude_ids or self.private_exclude_ids or self.groups_exclude_ids or self.channels_exclude_ids
        ):
            logger.info(
                "Excluded chats are not backed up (existing rows and files are kept; "
                "EXCLUDE_DELETE_EXISTING=true deletes them)"
            )
        if self.skip_media_chat_ids:
            cleanup_status = "will delete existing media" if self.skip_media_delete_existing else "keeps existing media"
            logger.info(f"Media downloads skipped for {len(self.skip_media_chat_ids)} chat(s) ({cleanup_status})")
        if not self.download_youtube_videos:
            cleanup_status = (
                "existing ones will be deleted"
                if self.youtube_videos_delete_existing
                else "existing ones are kept (YOUTUBE_VIDEOS_DELETE_EXISTING=true deletes them)"
            )
            logger.info(f"YouTube link-preview videos are not downloaded ({cleanup_status})")
        elif self.youtube_videos_delete_existing:
            logger.warning(
                "YOUTUBE_VIDEOS_DELETE_EXISTING is ignored while DOWNLOAD_YOUTUBE_VIDEOS=true "
                "(nothing is deleted when the download is enabled)"
            )
        if self.skip_topic_ids:
            total_topics = sum(len(t) for t in self.skip_topic_ids.values())
            logger.info(f"Topic filtering: skipping {total_topics} topic(s) across {len(self.skip_topic_ids)} chat(s)")
        if self.telegram_proxy:
            if self.telegram_proxy["proxy_type"] == "mtproxy":
                logger.info("Telegram proxy enabled (type=mtproxy)")
            else:
                logger.info("Telegram proxy enabled (type=socks5, rdns=%s)", self.telegram_proxy["rdns"])
            logger.debug(
                "Telegram proxy endpoint: %s:%s",
                self.telegram_proxy["addr"],
                self.telegram_proxy["port"],
            )

    def log_listener_summary(self) -> None:
        """The listener and event webhook settings, logged by the processes that run a listener.

        Only ``schedule`` and the standalone listener call this. Every other
        entry point (the viewer, the one-shot ``backup``, ``status``,
        ``export``...) starts no listener, so with ``ENABLE_LISTENER`` on by
        default these lines would claim live capture where nothing listens.
        Event webhooks are sent by the listener only, so their lines live here
        too.
        """
        if self.enable_listener:
            logger.info("ENABLE_LISTENER enabled - new messages, edits and chat changes are saved as they happen")
            logger.info(f"  LISTEN_EDITS: {self.listen_edits}")
            if self.listen_deletions:
                if self.deletion_mode == "soft":
                    logger.warning(
                        "  LISTEN_DELETIONS: true, DELETION_MODE=soft (default) - Messages will be marked deleted"
                    )
                else:
                    logger.warning(
                        "  ⚠️ LISTEN_DELETIONS: true, DELETION_MODE=hard - Messages will be DELETED from backup!"
                    )
            else:
                logger.info("  LISTEN_DELETIONS: false (backup protected)")
            if self.listen_new_messages:
                logger.info("  LISTEN_NEW_MESSAGES: true - New messages saved in real-time!")
            else:
                logger.info("  LISTEN_NEW_MESSAGES: false (messages saved on scheduled backup)")
            if self.listen_chat_actions:
                logger.info("  LISTEN_CHAT_ACTIONS: true - Chat metadata changes tracked!")
            logger.info(
                f"  Mass deletion protection: block if >{self.mass_operation_threshold} deletions in {self.mass_operation_window_seconds}s"
            )
        if self.event_webhook_enabled:
            # Never log the URL, at any level: Slack/Discord/ntfy URLs are
            # bearer capabilities (deliberate deviation from the proxy
            # DEBUG-endpoint precedent above).
            restriction = (
                f", restricted to {len(self.event_webhook_chat_ids)} chat(s)" if self.event_webhook_chat_ids else ""
            )
            logger.info(
                f"EVENT_WEBHOOK enabled - {self.event_webhook_method} on {', '.join(sorted(self.event_webhook_events))}{restriction}"
            )
            if not self.enable_listener:
                logger.warning("  EVENT_WEBHOOK_ENABLED has no effect: ENABLE_LISTENER=false")
            else:
                if "message_deleted" in self.event_webhook_events and not self.listen_deletions:
                    logger.warning("  message_deleted webhooks will never fire: LISTEN_DELETIONS=false")
                if "message_edited" in self.event_webhook_events and not self.listen_edits:
                    logger.warning("  message_edited webhooks will never fire: LISTEN_EDITS=false")
                if "message_new" in self.event_webhook_events and not self.listen_new_messages:
                    logger.warning("  message_new webhooks will never fire: LISTEN_NEW_MESSAGES=false")

    def _parse_part_size_kb(self, value: str | None) -> int:
        """Parse PARALLEL_DOWNLOAD_PART_SIZE_KB, clamping to a valid getFile size.

        Telegram requires the per-request limit to be a multiple of 4 KiB that
        divides 1 MiB and is at most 512 KiB. An invalid or out-of-range value
        is clamped to 512 KiB (the maximum, fewest requests) rather than raising,
        so a misconfigured knob never aborts an unattended backup.
        """
        valid = (4, 8, 16, 32, 64, 128, 256, 512)
        try:
            kb = int(value) if value else 512
        except ValueError:
            kb = 512
        if kb in valid:
            return kb
        # Snap down to the largest valid size not exceeding the request.
        for candidate in reversed(valid):
            if kb >= candidate:
                return candidate
        return valid[0]

    def get_parallel_download_min_size_bytes(self) -> int:
        """Minimum file size (bytes) that triggers the parallel download path."""
        return self.parallel_download_min_size_mb * 1024 * 1024

    def get_parallel_download_part_size_bytes(self) -> int:
        """Per-request chunk size in bytes for parallel downloads."""
        return self.parallel_download_part_size_kb * 1024

    def _parse_id_list(self, id_str: str) -> set:
        """Parse comma-separated ID string into a set of integers."""
        if not id_str or not id_str.strip():
            return set()
        return {int(id.strip()) for id in id_str.split(",") if id.strip()}

    def _parse_ordered_id_list(self, id_str: str) -> list[int]:
        """Parse a comma-separated ID string into a list of integers, in order, repeats dropped."""
        ids: list[int] = []
        for part in (id_str or "").split(","):
            if part.strip() and int(part.strip()) not in ids:
                ids.append(int(part.strip()))
        return ids

    def _validate_event_webhook(self) -> None:
        """Validate EVENT_WEBHOOK_* sub-options; on any problem warn + disable (#336).

        Warnings name the variable and the expected format but never echo the
        configured value: the URL is a bearer capability and headers may hold
        auth tokens. Runs only when EVENT_WEBHOOK_ENABLED=true.
        """

        def _disable(message: str) -> None:
            logger.warning(f"{message} - event webhook disabled")
            self.event_webhook_enabled = False

        # LAN targets (ntfy, Gotify, Apprise) are plain http, so both schemes
        # pass — but a bare scheme ("https://") must not: parse and require a
        # hostname, or the sender would fire doomed requests forever.
        parsed = urllib.parse.urlparse(self.event_webhook_url)
        if parsed.scheme not in {"http", "https"} or not parsed.hostname:
            _disable("EVENT_WEBHOOK_URL must be an http:// or https:// URL with a hostname")
            return
        if self.event_webhook_method not in {"POST", "PUT"}:
            _disable("EVENT_WEBHOOK_METHOD must be POST or PUT")
            return
        headers_raw = os.getenv("EVENT_WEBHOOK_HEADERS", "").strip()
        if headers_raw:
            try:
                parsed = json.loads(headers_raw)
            except json.JSONDecodeError:
                _disable("EVENT_WEBHOOK_HEADERS must be valid JSON")
                return
            if not isinstance(parsed, dict) or not all(
                isinstance(k, str) and isinstance(v, str) for k, v in parsed.items()
            ):
                _disable("EVENT_WEBHOOK_HEADERS must be a JSON object of string values")
                return
            self.event_webhook_headers = parsed
        # The declared Content-Type drives per-placeholder auto-escaping; when
        # absent, declare the default template's actual content type.
        if not any(k.lower() == "content-type" for k in self.event_webhook_headers):
            self.event_webhook_headers["Content-Type"] = "application/json; charset=utf-8"
        events_raw = os.getenv("EVENT_WEBHOOK_EVENTS", "").strip()
        if events_raw:
            requested = {part.strip().lower() for part in events_raw.split(",") if part.strip()}
            if not requested or not requested <= VALID_EVENTS:
                _disable("EVENT_WEBHOOK_EVENTS entries must be message_new, message_edited or message_deleted")
                return
            self.event_webhook_events = requested
        chat_ids_raw = os.getenv("EVENT_WEBHOOK_CHAT_IDS", "")
        try:
            self.event_webhook_chat_ids = self._parse_id_list(chat_ids_raw)
        except ValueError:
            _disable("EVENT_WEBHOOK_CHAT_IDS must be comma-separated integer chat ids")
            return

    def _validate_transcription(self) -> None:
        """Validate TRANSCRIPTION_* sub-options; warn and degrade, never abort.

        Warnings name the variable and the expected format but never echo the
        configured value. Runs only when TRANSCRIPTION_ENABLED=true. An empty
        URL is valid: it is the "no server configured" state the viewer nudges
        about. A bad URL disables the feature; a bad callback URL drops the
        callback and a malformed secret drops the secret, and polling, which
        always works, keeps going. The callback URL and the secret are not
        checked against each other: the backup sends the URL and the viewer
        holds the secret, so one process normally sees only one of them.
        """
        if self.transcription_url:
            if not _is_http_url(self.transcription_url):
                logger.warning(
                    "TRANSCRIPTION_URL must be an http:// or https:// URL with a hostname - transcription disabled"
                )
                self.transcription_enabled = False
                self.transcription_url = ""
                return
        if self.transcription_preset not in TRANSCRIPTION_PRESETS:
            logger.warning(
                "TRANSCRIPTION_PRESET must be one of lite, fast, best, fusion or auto - falling back to auto"
            )
            self.transcription_preset = "auto"
        if self.transcription_provider not in TRANSCRIPTION_PROVIDERS:
            logger.warning(
                "TRANSCRIPTION_PROVIDER must be one of "
                f"{', '.join(sorted(TRANSCRIPTION_PROVIDERS))} - falling back to auto"
            )
            self.transcription_provider = "auto"
        types_raw = os.getenv("TRANSCRIPTION_TYPES", "")
        if types_raw.strip():
            requested = {part.strip().lower() for part in types_raw.split(",") if part.strip()}
            unknown = requested - TRANSCRIPTION_VALID_TYPES
            if unknown:
                logger.warning(
                    f"TRANSCRIPTION_TYPES dropped {len(unknown)} unknown name(s) - "
                    "valid names are voice, video_note, audio, video and document"
                )
            accepted = requested & TRANSCRIPTION_VALID_TYPES
            self.transcription_types = accepted or set(TRANSCRIPTION_DEFAULT_TYPES)
        if self.transcription_max_upload_mb < 0:
            logger.warning("TRANSCRIPTION_MAX_UPLOAD_MB must be 0 (no limit) or more - no limit applied")
            self.transcription_max_upload_mb = 0
        if self.transcription_webhook_secret and not self.transcription_webhook_secret.startswith(
            TRANSCRIPTION_SECRET_PREFIX
        ):
            logger.warning("TRANSCRIPTION_WEBHOOK_SECRET must start with whsec_ - secret ignored")
            self.transcription_webhook_secret = ""
        if self.transcription_callback_url:
            if not _is_http_url(self.transcription_callback_url):
                logger.warning(
                    "TRANSCRIPTION_CALLBACK_URL must be an http:// or https:// URL with a hostname - "
                    "callback dropped, polling keeps working"
                )
                self.transcription_callback_url = ""

    def _parse_topic_skip_list(self, skip_str: str) -> dict[int, set[int]]:
        """Parse SKIP_TOPIC_IDS into {chat_id: {topic_id, ...}}.

        Format: chat_id:topic_id,chat_id:topic_id,...
        Example: -1001234567890:42,-1001234567890:1337,-1009876543210:7
        """
        result: dict[int, set[int]] = {}
        if not skip_str or not skip_str.strip():
            return result
        for entry in skip_str.split(","):
            entry = entry.strip()
            if not entry:
                continue
            if ":" not in entry:
                raise ValueError(f"Invalid SKIP_TOPIC_IDS entry '{entry}': expected format chat_id:topic_id")
            chat_part, topic_part = entry.split(":", 1)
            try:
                chat_id = int(chat_part.strip())
                topic_id = int(topic_part.strip())
            except ValueError as e:
                raise ValueError(
                    f"Invalid SKIP_TOPIC_IDS entry '{entry}': chat_id and topic_id must be integers"
                ) from e
            result.setdefault(chat_id, set()).add(topic_id)
        return result

    def _parse_accounts(self) -> tuple[list[AccountConfig], bool]:
        """Parse TG_ACCOUNT_<N>_* into an ordered account list.

        Returns ``(accounts, indexed)`` where ``indexed`` is True when any
        TG_ACCOUNT_* variable declared an account and False when the single
        account was synthesized from the legacy TELEGRAM_* variables.

        Session-name resolution: TG_ACCOUNT_<N>_SESSION_NAME wins when set;
        account 1 then falls back to the legacy chain (SESSION_NAME env →
        'telegram_backup') so an existing deployment keeps its session file,
        and accounts 2+ fall back to 'telegram_backup_account<N>'.

        Error messages name the offending VARIABLE, never its value: the
        values are credentials and phone numbers (PII).
        """
        declared: dict[int, dict[str, str]] = {}
        filter_overrides: dict[int, dict[str, str]] = {}
        for key, value in os.environ.items():
            if not key.startswith("TG_ACCOUNT_"):
                continue
            match = _TG_ACCOUNT_ENV_RE.match(key)
            if match is None:
                raise ValueError(
                    f"Unrecognized account variable '{key}'. Expected TG_ACCOUNT_<N>_API_ID / _API_HASH / "
                    "_PHONE_NUMBER / _LABEL / _SESSION_NAME, or a per-account filter override "
                    "(_CHAT_IDS, _CHAT_TYPES, _INCLUDE/_EXCLUDE_CHAT_IDS, the PRIVATE_/GROUPS_/CHANNELS_ "
                    "variants, _PRIORITY_CHAT_IDS, _SKIP_MEDIA_CHAT_IDS, _INCLUDE_FOLDER_IDS and its "
                    "PRIVATE_/GROUPS_/CHANNELS_ variants), with N starting at 1 (no leading zeros)."
                )
            # docker-compose's ${VAR:-} idiom injects empty strings for unset
            # host variables; treat them exactly like absent variables.
            if not value.strip():
                continue
            suffix = match.group(2)
            # Filter overrides never make an account "declared": a legacy
            # zero-config install may override account 1's filters without
            # being forced into indexed mode (and its credential triple).
            target = filter_overrides if suffix in _TG_ACCOUNT_FILTER_SUFFIXES else declared
            target.setdefault(int(match.group(1)), {})[suffix] = value.strip()
        self._account_filter_overrides = filter_overrides

        if not declared:
            # Zero-config upgrade: byte-identical single-account behavior,
            # including the credentials-optional viewer case (the Nones).
            # 'default' matches the label migration 022 seeds on row 1, so the
            # runtime's claim of that row rewrites nothing.
            return [
                AccountConfig(
                    index=1,
                    api_id=self.api_id,
                    api_hash=self.api_hash,
                    phone=self.phone,
                    label="default",
                    session_name=self.session_name,
                    session_path=self.session_path,
                )
            ], False

        indexes = sorted(declared)
        if indexes != list(range(1, len(indexes) + 1)):
            missing = next(i for i in range(1, max(indexes) + 1) if i not in declared)
            raise ValueError(
                f"TG_ACCOUNT_* indexes must be contiguous starting at 1: "
                f"account {max(indexes)} is declared but TG_ACCOUNT_{missing}_API_ID is missing"
            )

        accounts: list[AccountConfig] = []
        phone_owner: dict[str, int] = {}
        session_owner: dict[str, int] = {}
        for index in indexes:
            variables = declared[index]
            missing_suffixes = [s for s in _TG_ACCOUNT_REQUIRED_SUFFIXES if s not in variables]
            if missing_suffixes:
                names = ", ".join(f"TG_ACCOUNT_{index}_{suffix}" for suffix in missing_suffixes)
                raise ValueError(f"Account {index} is incomplete: {names} missing")
            try:
                api_id = int(variables["API_ID"])
            except ValueError:
                # ``from None`` on purpose: the chained int() error would echo
                # the raw value, and these messages never carry values.
                raise ValueError(f"TG_ACCOUNT_{index}_API_ID must be an integer") from None

            phone = variables["PHONE_NUMBER"]
            if phone in phone_owner:
                raise ValueError(
                    f"TG_ACCOUNT_{index}_PHONE_NUMBER duplicates TG_ACCOUNT_{phone_owner[phone]}_PHONE_NUMBER: "
                    "each account must be a distinct Telegram identity"
                )
            phone_owner[phone] = index

            if index == 1:
                # Account 1 keeps the legacy resolution so no existing
                # deployment ever re-logins after declaring indexed accounts.
                session_name = variables.get("SESSION_NAME") or self.session_name
            else:
                session_name = variables.get("SESSION_NAME") or f"telegram_backup_account{index}"
            if session_name in session_owner:
                raise ValueError(
                    f"Accounts {session_owner[session_name]} and {index} resolve to the same session file: "
                    f"set a distinct TG_ACCOUNT_{index}_SESSION_NAME (two clients sharing one Telethon "
                    "session corrupt it)"
                )
            session_owner[session_name] = index

            accounts.append(
                AccountConfig(
                    index=index,
                    api_id=api_id,
                    api_hash=variables["API_HASH"],
                    phone=phone,
                    label=variables.get("LABEL") or ("default" if index == 1 else f"account{index}"),
                    session_name=session_name,
                    session_path=os.path.join(self.session_dir, session_name),
                )
            )
        return accounts, True

    def _resolve_account_filters(self) -> dict[int, AccountFilters]:
        """Effective capture filters per account (8.1, #313).

        A TG_ACCOUNT_<N>_<FILTER> variable wins for that account; the global
        variable is the fallback, mirroring how sessions resolve. An empty
        indexed value inherits — the compose ${VAR:-} idiom injects empty
        strings, and silently clearing a whitelist would widen capture — so
        explicit-empty is spelled with the literal token ``none`` ("no
        whitelist for this account" / "no entries in this list").
        """
        overrides = self._account_filter_overrides
        known = {account.index for account in self.accounts}
        orphaned = sorted(set(overrides) - known)
        if orphaned:
            raise ValueError(
                f"TG_ACCOUNT_{orphaned[0]}_* filter variables are declared but no account {orphaned[0]} "
                f"exists ({len(known)} account(s) configured)"
            )

        # Folder ids are numbered per Telegram account, unlike chat ids: folder 7 of
        # one account is unrelated to folder 7 of another. With several accounts,
        # an unprefixed *_INCLUDE_FOLDER_IDS may apply to one account at most;
        # every other account has to set its own value, or none.
        if len(self.accounts) > 1:
            folder_globals = (
                ("INCLUDE_FOLDER_IDS", "GLOBAL_INCLUDE_FOLDER_IDS", self.global_include_folder_ids),
                ("PRIVATE_INCLUDE_FOLDER_IDS", "PRIVATE_INCLUDE_FOLDER_IDS", self.private_include_folder_ids),
                ("GROUPS_INCLUDE_FOLDER_IDS", "GROUPS_INCLUDE_FOLDER_IDS", self.groups_include_folder_ids),
                ("CHANNELS_INCLUDE_FOLDER_IDS", "CHANNELS_INCLUDE_FOLDER_IDS", self.channels_include_folder_ids),
            )
            for suffix, env_name, global_value in folder_globals:
                if not global_value:
                    continue
                inheriting = [a.index for a in self.accounts if overrides.get(a.index, {}).get(suffix) is None]
                if len(inheriting) > 1:
                    raise ValueError(
                        f"{env_name} would apply to accounts {', '.join(map(str, inheriting))}, but folder ids are "
                        f"numbered per Telegram account. Scope it with TG_ACCOUNT_<N>_{suffix} for all but one of "
                        "them (a folder id list, or none)."
                    )

        resolved: dict[int, AccountFilters] = {}
        for account in self.accounts:
            raw = overrides.get(account.index, {})

            def ids(suffix: str, global_value: set, raw: dict = raw) -> frozenset:
                value = raw.get(suffix)
                if value is None:
                    return frozenset(global_value)
                if value.lower() == "none":
                    return frozenset()
                return frozenset(self._parse_id_list(value))

            types_value = raw.get("CHAT_TYPES")
            if types_value is None:
                chat_types = tuple(self.chat_types)
            elif types_value.lower() == "none":
                chat_types = ()
            else:
                chat_types = tuple(ct.strip().lower() for ct in types_value.split(",") if ct.strip())
                invalid = set(chat_types) - _VALID_CHAT_TYPES
                if invalid:
                    raise ValueError(
                        f"TG_ACCOUNT_{account.index}_CHAT_TYPES has invalid chat types: {sorted(invalid)}. "
                        f"Valid options are: {sorted(_VALID_CHAT_TYPES)}"
                    )

            resolved[account.index] = AccountFilters(
                chat_ids=ids("CHAT_IDS", self.chat_ids),
                chat_types=chat_types,
                global_include_ids=ids("INCLUDE_CHAT_IDS", self.global_include_ids),
                global_exclude_ids=ids("EXCLUDE_CHAT_IDS", self.global_exclude_ids),
                private_include_ids=ids("PRIVATE_INCLUDE_CHAT_IDS", self.private_include_ids),
                private_exclude_ids=ids("PRIVATE_EXCLUDE_CHAT_IDS", self.private_exclude_ids),
                groups_include_ids=ids("GROUPS_INCLUDE_CHAT_IDS", self.groups_include_ids),
                groups_exclude_ids=ids("GROUPS_EXCLUDE_CHAT_IDS", self.groups_exclude_ids),
                channels_include_ids=ids("CHANNELS_INCLUDE_CHAT_IDS", self.channels_include_ids),
                channels_exclude_ids=ids("CHANNELS_EXCLUDE_CHAT_IDS", self.channels_exclude_ids),
                priority_chat_ids=ids("PRIORITY_CHAT_IDS", self.priority_chat_ids),
                skip_media_chat_ids=ids("SKIP_MEDIA_CHAT_IDS", self.skip_media_chat_ids),
                global_include_folder_ids=ids("INCLUDE_FOLDER_IDS", self.global_include_folder_ids),
                private_include_folder_ids=ids("PRIVATE_INCLUDE_FOLDER_IDS", self.private_include_folder_ids),
                groups_include_folder_ids=ids("GROUPS_INCLUDE_FOLDER_IDS", self.groups_include_folder_ids),
                channels_include_folder_ids=ids("CHANNELS_INCLUDE_FOLDER_IDS", self.channels_include_folder_ids),
            )
        return resolved

    def filters_for(self, index: int) -> AccountFilters:
        """The effective capture filters of the account at env index ``index``."""
        return self.account_filters[index]

    def for_account(self, index: int) -> AccountScopedConfig:
        """The config view the capture workers of account ``index`` receive."""
        return AccountScopedConfig(self, index, self.filters_for(index))

    def normalize_filter_ids(self, existing_ids: set) -> tuple[int, int]:
        """Legacy single-account twin of AccountScopedConfig.normalize_filter_ids."""
        corrected, unresolved = _normalize_id_set_attrs(self, existing_ids)
        if corrected:
            self.whitelist_mode = len(self.chat_ids) > 0
        topic_corrected, topic_unresolved = self._normalize_skip_topic_keys(existing_ids)
        return corrected + topic_corrected, unresolved + topic_unresolved

    def _normalize_skip_topic_keys(self, existing_ids: set) -> tuple[int, int]:
        """Auto-correct SKIP_TOPIC_IDS chat keys (shared across accounts)."""
        if not self.skip_topic_ids:
            return 0, 0
        rebuilt: dict[int, set[int]] = {}
        corrected = 0
        unresolved = 0
        for old_key, topics in self.skip_topic_ids.items():
            new_key = old_key
            if old_key not in existing_ids:
                marked_key = -1000000000000 - old_key
                if old_key > 0 and marked_key in existing_ids:
                    new_key = marked_key
                    corrected += 1
                else:
                    unresolved += 1
            rebuilt.setdefault(new_key, set()).update(topics)
        if corrected:
            self.skip_topic_ids = rebuilt
        return corrected, unresolved

    def should_skip_topic(self, chat_id: int, topic_id: int | None) -> bool:
        """Check if a specific topic in a chat should be skipped.

        Args:
            chat_id: Telegram chat ID (marked format)
            topic_id: Forum topic ID (reply_to_top_id), or None for non-topic messages

        Returns:
            True if this topic should be skipped, False otherwise
        """
        if not self.skip_topic_ids:
            return False
        skip_set = self.skip_topic_ids.get(chat_id)
        if skip_set is None:
            return False
        if topic_id is None:
            # General-topic messages carry NO reply_to metadata (Telegram sets
            # top_msg_id "except for the 'General' topic"), so the natural
            # exclusion spelling chat:1 could never fire — while the topic
            # SIDEBAR honored it, signalling an exclusion that wasn't
            # happening. The archive's own General bucket is
            # coalesce(reply_to_top_id, 1); the filter mirrors it: excluding
            # topic 1 excludes exactly the messages the viewer files under
            # General.
            return 1 in skip_set
        return topic_id in skip_set

    def _get_required_env(self, key: str, value_type: type):
        """
        Get a required environment variable and convert to specified type.

        Args:
            key: Environment variable name
            value_type: Type to convert the value to (int or str)

        Returns:
            Converted environment variable value

        Raises:
            ValueError: If environment variable is not set
        """
        value = os.getenv(key)
        if value is None or value == "":
            raise ValueError(
                f"Required environment variable '{key}' is not set. Please set it in your .env file or environment."
            )

        try:
            if value_type == int:
                return int(value)
            return value
        except ValueError as e:
            raise ValueError(f"Environment variable '{key}' must be a valid {value_type.__name__}: {e}")

    def _validate_chat_types(self):
        """Validate that chat types are valid options.

        Empty chat_types list is allowed - this enables "whitelist-only" mode
        where only explicitly included chat IDs are backed up.
        """
        valid_types = _VALID_CHAT_TYPES
        invalid_types = set(self.chat_types) - valid_types

        if invalid_types:
            raise ValueError(f"Invalid chat types: {invalid_types}. Valid options are: {valid_types}")

    def _validate_media_types(self):
        """Validate that DOWNLOAD_MEDIA_TYPES tokens are known media types.

        Empty set is allowed - it means "download every media type".
        """
        invalid_types = self.download_media_types - _VALID_MEDIA_TYPES

        if invalid_types:
            raise ValueError(f"Invalid media types: {invalid_types}. Valid options are: {sorted(_VALID_MEDIA_TYPES)}")

    def _validate_document_mime_types(self, raw_values: list[str]):
        """Validate that DOWNLOAD_DOCUMENT_MIME_TYPES values are full MIME types.

        Empty list is allowed - it means "download every document".

        Same contract as _validate_media_types: name the token that is wrong.
        A value that cannot match anything must fail here rather than quietly
        archiving zero document bodies, which is what ``image/*`` or ``pdf``
        did - the only trace was a debug line the default LOG_LEVEL hides.
        """
        invalid_types = sorted(raw for raw in raw_values if not _MIME_TYPE_RE.fullmatch(_normalize_mime_type(raw)))

        if invalid_types:
            raise ValueError(
                f"Invalid document MIME types: {invalid_types}. Each value must be a full type/subtype "
                "such as 'application/pdf'; wildcards and bare extensions are not supported."
            )

    def _ensure_directories(self):
        """Create necessary directories if they don't exist."""
        os.makedirs(self.backup_path, exist_ok=True)
        os.makedirs(self.session_dir, exist_ok=True)

        # Ensure database directory exists
        db_dir = os.path.dirname(self.database_path)
        os.makedirs(db_dir, exist_ok=True)

        if self.download_media:
            os.makedirs(self.media_path, exist_ok=True)

    def should_backup_chat_type(self, is_user: bool, is_group: bool, is_channel: bool, is_bot: bool = False) -> bool:
        """
        Determine if a chat should be backed up based on its type.

        Args:
            is_user: True if chat is a private conversation (non-bot)
            is_group: True if chat is a group
            is_channel: True if chat is a channel
            is_bot: True if chat is a bot conversation

        Returns:
            True if chat should be backed up, False otherwise
        """
        if is_bot and "bots" in self.chat_types:
            return True
        if is_user and "private" in self.chat_types:
            return True
        if is_group and "groups" in self.chat_types:
            return True
        if is_channel and "channels" in self.chat_types:
            return True
        return False

    def should_backup_chat(
        self, chat_id: int, is_user: bool, is_group: bool, is_channel: bool, is_bot: bool = False
    ) -> bool:
        """
        Determine if a chat should be backed up based on its ID and type.

        Two modes:

        MODE 1 - Whitelist Mode (CHAT_IDS is set):
            Backup ONLY the chats in CHAT_IDS. Everything else is ignored.
            Simple, explicit, no ambiguity.

        MODE 2 - Type-based Mode (CHAT_IDS not set):
            Filtering logic (Priority Order):
            1. Global Exclude (Blacklist) -> Skip
            2. Type-Specific Exclude -> Skip
            3. Global Include -> Backup (additive)
            4. Type-Specific Include -> Backup (additive for that type)
            5. Chat Type Filter (CHAT_TYPES) -> Backup if matches

        Args:
            chat_id: Telegram chat ID
            is_user: True if chat is a private conversation (non-bot)
            is_group: True if chat is a group
            is_channel: True if chat is a channel
            is_bot: True if chat is a bot conversation

        Returns:
            True if chat should be backed up, False otherwise
        """
        # =====================================================================
        # MODE 1: Whitelist Mode - CHAT_IDS takes absolute priority
        # =====================================================================
        if self.whitelist_mode:
            return chat_id in self.chat_ids

        # =====================================================================
        # MODE 2: Type-based Mode
        # =====================================================================

        # 1. Global Exclude
        if chat_id in self.global_exclude_ids:
            return False

        # 2. Type-Specific Exclude (bots use private exclude lists)
        if (is_user or is_bot) and chat_id in self.private_exclude_ids:
            return False
        if is_group and chat_id in self.groups_exclude_ids:
            return False
        if is_channel and chat_id in self.channels_exclude_ids:
            return False

        # 3. Global Include (acts as whitelist - if set, ONLY these are backed up)
        if self.global_include_ids or self.global_include_folder_ids:
            return chat_id in self.global_include_ids or chat_id in self.global_include_folder_chat_ids

        # 4. Type-Specific Include (bots use private include lists; folder-resolved
        # ids are additive alongside the static *_INCLUDE_CHAT_IDS lists)
        if (is_user or is_bot) and (self.private_include_ids or self.private_include_folder_ids):
            return chat_id in self.private_include_ids or chat_id in self.private_include_folder_chat_ids
        if is_group and (self.groups_include_ids or self.groups_include_folder_ids):
            return chat_id in self.groups_include_ids or chat_id in self.groups_include_folder_chat_ids
        if is_channel and (self.channels_include_ids or self.channels_include_folder_ids):
            return chat_id in self.channels_include_ids or chat_id in self.channels_include_folder_chat_ids

        # 5. Chat Type Filter (only if no include lists are set)
        return self.should_backup_chat_type(is_user, is_group, is_channel, is_bot)

    @property
    def has_folder_include_filters(self) -> bool:
        """Whether any *_INCLUDE_FOLDER_IDS var is configured for this scope.

        Gates the extra live GetDialogFiltersRequest call each backup cycle
        (see TelegramBackup._sync_folder_include_filters) so accounts not
        using this feature pay nothing extra for it.
        """
        return bool(
            self.global_include_folder_ids
            or self.private_include_folder_ids
            or self.groups_include_folder_ids
            or self.channels_include_folder_ids
        )

    def update_folder_resolved_chat_ids(
        self,
        *,
        global_ids: frozenset | set = frozenset(),
        private_ids: frozenset | set = frozenset(),
        group_ids: frozenset | set = frozenset(),
        channel_ids: frozenset | set = frozenset(),
    ) -> None:
        """Replace this cycle's live folder-membership snapshot used by should_backup_chat."""
        self.global_include_folder_chat_ids = frozenset(global_ids)
        self.private_include_folder_chat_ids = frozenset(private_ids)
        self.groups_include_folder_chat_ids = frozenset(group_ids)
        self.channels_include_folder_chat_ids = frozenset(channel_ids)

    def get_max_media_size_bytes(self) -> int:
        """Maximum media file size in bytes; 0 (or negative) means no limit.

        0 disabling the cap is the meaning 0 already carries across this
        config surface (DOWNLOAD_TIMEOUT_SECONDS, MEDIA_FLOOD_SLEEP_THRESHOLD,
        WHITELIST_RESOLVE_DIALOG_LIMIT). It used to mean "skip every file
        with a nonzero size" — silently, at DEBUG level.
        """
        if self.max_media_size_mb <= 0:
            return sys.maxsize
        return self.max_media_size_mb * 1024 * 1024

    def should_download_media_for_chat(self, chat_id: int) -> bool:
        """
        Determine if media should be downloaded for a specific chat.

        Args:
            chat_id: Telegram chat ID (marked format)

        Returns:
            True if media should be downloaded, False if skipped
        """
        # If global media download is disabled, return False
        if not self.download_media:
            return False

        # Check if chat is in skip list
        if chat_id in self.skip_media_chat_ids:
            return False

        return True

    def should_download_media_type(self, media_type: str | None) -> bool:
        """
        Determine if a classified media type passes DOWNLOAD_MEDIA_TYPES.

        Args:
            media_type: type string from classify_media_type()

        Returns:
            True when the type is downloadable (empty filter = every type)
        """
        if not self.download_media_types:
            return True

        return media_type in self.download_media_types

    def document_mime_allowed(self, mime_type: str | None, file_name: str | None = None) -> bool:
        """
        Determine if a document passes DOWNLOAD_DOCUMENT_MIME_TYPES.

        Matches the declared MIME type exactly (case-insensitive) or, when the
        document carries a useless MIME (e.g. application/octet-stream), the
        filename extension derived from the configured MIME types.

        Args:
            mime_type: document MIME type (may be None)
            file_name: document filename (may be None)

        Returns:
            True when the document is downloadable (empty filter = every document)
        """
        if not self.download_document_mime_types:
            return True

        if mime_type and _normalize_mime_type(mime_type) in self.download_document_mime_types:
            return True

        if file_name:
            extension = os.path.splitext(file_name)[1].lower()
            if extension and extension in self.download_document_mime_extensions:
                return True

        return False

    def validate_credentials(self):
        """Ensure Telegram credentials are present for every configured account."""
        if self._indexed_accounts:
            # Indexed TG_ACCOUNT_<N>_* accounts were validated for complete
            # triples (and an integer API_ID) when they were parsed, so being
            # here means every declared account is whole.
            return
        if not all([self.api_id, self.api_hash, self.phone]):
            raise ValueError(
                "Missing required Telegram credentials (TELEGRAM_API_ID, TELEGRAM_API_HASH, TELEGRAM_PHONE). "
                "Please set them in your .env file."
            )

    def get_telegram_client_kwargs(self) -> dict:
        """Get shared TelegramClient keyword arguments.

        ``flood_sleep_threshold=0`` forces Telethon to raise FloodWaitError
        instead of silently sleeping, so long waits become visible in the log
        via ``iter_messages_with_flood_retry``. Media downloads and
        get_dialogs() calls temporarily raise the client threshold via
        ``absorb_media_floods`` (#232 for media / MEDIA_FLOOD_SLEEP_THRESHOLD,
        #295 for dialogs / DIALOG_FLOOD_SLEEP_THRESHOLD); everything else
        keeps 0 so floods stay visible in app logs (#124).
        """
        kwargs: dict = {"flood_sleep_threshold": 0, **telegram_device_kwargs(self.telegram_device_model)}
        kwargs.update(_telegram_proxy_client_kwargs(self.telegram_proxy))
        return kwargs


def setup_logging(config: Config):
    """
    Configure logging for the application.

    Args:
        config: Configuration object with log level
    """
    logging.basicConfig(
        level=config.log_level,
        format="%(asctime)s - %(name)s - %(levelname)s - %(message)s",
        datefmt="%Y-%m-%d %H:%M:%S",
    )

    # Set Telethon logging to WARNING to reduce noise
    logging.getLogger("telethon").setLevel(logging.WARNING)
    # httpx logs every request's full URL at INFO. The transcription server
    # and the event webhook URLs never belong in the container log.
    logging.getLogger("httpx").setLevel(logging.WARNING)


if __name__ == "__main__":
    # Test configuration loading
    try:
        config = Config()
        setup_logging(config)
        logger.info("Configuration test successful")
        logger.info(f"API ID: {config.api_id}")
        # This self-test needs to report that a phone number parsed, not what it
        # is: the number is PII and setup_logging sends this to stderr, which is
        # captured wherever the check runs. bool() is applied before the logging
        # call so the statement itself never reads the attribute.
        phone_configured = bool(config.phone)
        logger.info(f"Phone configured: {phone_configured}")
        logger.info(f"Schedule: {config.schedule}")
        logger.info(f"Chat types: {config.chat_types}")
    except ValueError as e:
        print(f"Configuration error: {e}")
