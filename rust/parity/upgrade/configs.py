"""Compare Python and Rust configuration loading over every documented example.

The driver reads the checkout's docs, READMEs, example env files and compose
file, and lists every environment-variable combination they show. It replaces
every value with a synthetic value of the same shape, then loads each
combination twice, offline: once with ``telegram_archive.config.Config`` and
once with the ``ta-config`` probe (``rust/crates/ta-config/examples/config_probe.rs``).
Both print the same JSON projection. The driver compares the projections and
the directories each loader created.

Nothing contacts a server. Values that can hold credentials or personal data
are never printed: the probes replace them with the id of the synthetic value
the driver fed in. Original example values are reduced to a shape name and a
short digest in the inventory.

Run from the checkout root with Python 3.14::

    python3.14 -m rust.parity.upgrade.configs --inventory
    python3.14 -m rust.parity.upgrade.configs --candidate rust/target/debug/examples/config_probe

``--help`` lists every option. Exit status: 0 when every case matches, 1 when
any differs, 2 when the run is invalid (a probe crashed, timed out, printed
something that is not a projection, or the candidate changed during the run).
"""

import argparse
import hashlib
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
from dataclasses import dataclass, field
from pathlib import Path

HERE = Path(__file__).resolve()
ROOT_TOKEN = "{ROOT}"
TIMEOUT = 45

# ---------------------------------------------------------------------------
# Keys
# ---------------------------------------------------------------------------

KEY_RE = re.compile(r"[A-Z][A-Z0-9]*(?:_[A-Z0-9]+)+")
TG_ACCOUNT_RE = re.compile(r"^TG_ACCOUNT_([1-9][0-9]*)_([A-Z0-9_]+)$")
TEMPLATED_RE = re.compile(r"\b[A-Z][A-Z0-9_]*<[A-Za-z]+>[A-Z0-9_]*=")
ISSUE_KEY_RE = re.compile(r"^[A-Z][A-Z0-9_]{1,127}$")

# The harness owns these: an example never sets them for the loaders.
HARNESS_KEYS = frozenset({"HOME", "TMPDIR", "PATH", "LANG", "TZ", "NO_COLOR", "SHELL", "USER", "PWD"})
HARNESS_PREFIXES = ("PYTHON", "LC_", "DYLD_", "LD_", "RUST", "CARGO_", "__")

ACCOUNT_CREDENTIALS = {"API_ID": "api_id", "API_HASH": "api_hash", "PHONE_NUMBER": "phone", "LABEL": "label"}
CHAT_TYPES = frozenset({"private", "groups", "channels", "bots"})
MEDIA_TYPES = frozenset(
    {"photo", "video", "video_note", "animation", "voice", "audio", "sticker", "document", "webpage"}
)
TRANSCRIPTION_TYPES = frozenset({"voice", "video_note", "audio", "video", "document"})
BOOL_WORDS = frozenset({"1", "true", "yes", "on", "0", "false", "no", "off", "t", "y", "f", "n"})


@dataclass(frozen=True)
class Kind:
    name: str
    secret: bool = False
    vocab: frozenset = frozenset()
    bounds: tuple = (None, None)


def _vocab(name, words, secret=False):
    return Kind(name, secret, frozenset(words))


EXPLICIT_KINDS = {
    "TELEGRAM_API_ID": Kind("api_id", True),
    "TELEGRAM_API_HASH": Kind("api_hash", True),
    "TELEGRAM_PHONE": Kind("phone", True),
    "SESSION_NAME": Kind("session"),
    "BACKUP_PATH": Kind("path"),
    "SESSION_DIR": Kind("path"),
    "DATABASE_PATH": Kind("path"),
    "DATABASE_DIR": Kind("path"),
    "DB_PATH": Kind("path"),
    "TELEGRAM_PROXY_TYPE": _vocab("vocab", {"socks5", "mtproxy"}),
    "TELEGRAM_PROXY_ADDR": Kind("host", True),
    "TELEGRAM_PROXY_PORT": Kind("int", bounds=(1, 65535)),
    "TELEGRAM_PROXY_USERNAME": Kind("secret", True),
    "TELEGRAM_PROXY_PASSWORD": Kind("secret", True),
    "TELEGRAM_PROXY_SECRET": Kind("mtsecret", True),
    "TELEGRAM_PROXY_RDNS": Kind("bool"),
    "TELEGRAM_DEVICE_MODEL": Kind("text", True),
    "LOG_LEVEL": _vocab("vocab", {"notset", "debug", "info", "warn", "warning", "error", "critical", "fatal"}),
    "DELETION_MODE": _vocab("vocab", {"soft", "hard"}),
    "PUSH_NOTIFICATIONS": _vocab("vocab", {"off", "basic", "full"}),
    "TRANSCRIPTION_PRESET": _vocab("vocab", {"auto", "fast", "lite", "best", "fusion"}),
    "TRANSCRIPTION_PROVIDER": _vocab("vocab", {"auto", "akou", "openai", "deepgram", "assemblyai", "elevenlabs"}),
    "EVENT_WEBHOOK_METHOD": _vocab("vocab", {"post", "put", "get", "patch", "delete"}),
    "DB_TYPE": _vocab("vocab", {"sqlite", "postgresql", "postgres"}),
    "CHAT_TYPES": _vocab("vocab_csv", CHAT_TYPES),
    "DOWNLOAD_MEDIA_TYPES": _vocab("vocab_csv", MEDIA_TYPES),
    "TRANSCRIPTION_TYPES": _vocab("vocab_csv", TRANSCRIPTION_TYPES),
    "EVENT_WEBHOOK_EVENTS": _vocab("vocab_csv", {"message_edited", "message_deleted", "message_new"}),
    "DOWNLOAD_DOCUMENT_MIME_TYPES": Kind("mime_csv"),
    "SKIP_TOPIC_IDS": Kind("topics"),
    "EVENT_WEBHOOK_URL": Kind("url", True),
    "TRANSCRIPTION_URL": Kind("url", True),
    "TRANSCRIPTION_CALLBACK_URL": Kind("url", True),
    "EVENT_WEBHOOK_HEADERS": Kind("headers", True),
    "EVENT_WEBHOOK_BODY_TEMPLATE": Kind("text", True),
    "EVENT_WEBHOOK_CHAT_IDS": Kind("ids"),
    "TRANSCRIPTION_PRIORITY_CHAT_IDS": Kind("ids"),
    "DISPLAY_CHAT_IDS": Kind("ids"),
    "TRANSCRIPTION_API_KEY": Kind("secret", True),
    "TRANSCRIPTION_WEBHOOK_SECRET": Kind("whsec", True),
    "TRANSCRIPTION_MODEL": Kind("text", True),
    "TRANSCRIPTION_LANGUAGE": Kind("lang", True),
    "TRANSCRIPTION_HOTWORDS": Kind("text_csv", True),
    "VIEWER_TIMEZONE": Kind("tz"),
    "VAPID_PRIVATE_KEY": Kind("secret", True),
    "VAPID_PUBLIC_KEY": Kind("secret", True),
    "VAPID_CONTACT": Kind("contact", True),
    "STATS_CALCULATION_HOUR": Kind("int", bounds=(0, 23)),
    "SCHEDULE": Kind("cron"),
    "MEDIA_OPEN_CMD": Kind("text", True),
    "MEDIA_OPEN_PATH_CMD": Kind("text", True),
    "DATABASE_URL": Kind("dburl", True),
    "POSTGRES_HOST": Kind("host", True),
    "POSTGRES_USER": Kind("secret", True),
    "POSTGRES_PASSWORD": Kind("secret", True),
    "POSTGRES_PORT": Kind("int", bounds=(1, 65535)),
    "POSTGRES_DB": Kind("text", True),
}

# Clamps and ranges from both loaders. A substitute stays on the same side of
# each bound as the example value, so clamping behaves the same.
BOUNDS = {
    "PARALLEL_DOWNLOAD_CONNECTIONS": (2, 8),
    "PARALLEL_DOWNLOAD_MIN_SIZE_MB": (1, None),
    "PARALLEL_DOWNLOAD_PART_SIZE_KB": (4, 512),
    "CHECKPOINT_INTERVAL": (1, None),
    "MASS_OPERATION_THRESHOLD": (1, None),
    "MASS_OPERATION_WINDOW_SECONDS": (1, None),
    "REACTION_RESWEEP_MAX_PER_CHAT": (1, None),
    "TRANSCRIPTION_BACKFILL_PER_RUN": (1, None),
    "SYNC_DELETIONS_EDITS_DAYS": (0, None),
    "SYNC_DELETIONS_EDITS_OLDER_PER_RUN": (0, None),
    "REACTION_RESWEEP_DAYS": (0, None),
    "REACTION_RESWEEP_BATCH_DELAY_SECONDS": (0, None),
    "TRANSCRIPTION_DRAIN_INTERVAL_MINUTES": (0, None),
    "TRANSCRIPTION_ASK_RATE_LIMIT": (0, None),
    "TRANSCRIPTION_ASK_MAX_OPEN": (0, None),
    "TRANSCRIPTION_MAX_UPLOAD_MB": (0, None),
    "MAX_MEDIA_SIZE_MB": (0, None),
}
PART_SIZES = (4, 8, 16, 32, 64, 128, 256, 512)

PY_TYPED = re.compile(r"_parse_(bool|int|float)_env\(\s*\"([A-Z][A-Z0-9_]*)\"")
PY_IDS = re.compile(
    r"_parse_(?:ordered_)?id_list\(\s*os\.getenv\(\s*\"([A-Z][A-Z0-9_]*)\"[^)]*\)"
    r"(?:\s*or\s*os\.getenv\(\s*\"([A-Z][A-Z0-9_]*)\")?"
)
PY_READ = re.compile(r"(?:os\.getenv|os\.environ\.get|_parse_(?:bool|int|float)_env)\(\s*\"([A-Z][A-Z0-9_]*)\"")
PY_SUFFIXES = re.compile(r"_TG_ACCOUNT_(?:CREDENTIAL|FILTER)_SUFFIXES\s*=\s*\(([^)]*)\)", re.S)
RS_LITERAL = re.compile(r"\"([A-Z][A-Z0-9]*(?:_[A-Z0-9]+)+)\"")
RS_READ = re.compile(
    r"\b(?:env\.(?:flag|int|float|ids|raw|trimmed|get)|choice|positive|boolean|integer)\(\s*\"([A-Z][A-Z0-9_]*)\""
)
RS_ACCOUNT_ONLY = frozenset({"API_ID", "API_HASH", "PHONE_NUMBER"})


@dataclass
class Universe:
    python: set
    rust: set
    issue: set
    account_suffixes: set
    kinds: dict

    @property
    def keys(self):
        return self.python | self.rust | self.issue

    def known(self, key):
        match = TG_ACCOUNT_RE.match(key)
        return key in self.keys or (match is not None and match.group(2) in self.account_suffixes)


def scan_python(text):
    keys = {k for k in PY_READ.findall(text) if not harness_key(k)}
    kinds = {key: Kind(kind) for kind, key in PY_TYPED.findall(text)}
    for first, second in PY_IDS.findall(text):
        for key in filter(None, (first, second)):
            kinds[key] = Kind("ids")
            keys.add(key)
    suffixes = set()
    for group in PY_SUFFIXES.findall(text):
        suffixes.update(re.findall(r"\"([A-Z_]+)\"", group))
    return keys, kinds, suffixes


def scan_rust(texts):
    keys = set()
    for text in texts:
        # Drop unit tests: their literals are fixtures, not keys the loader reads.
        text = re.split(r"\n#\[(?:cfg\(test\)|test)\]", text, maxsplit=1)[0]
        keys.update(RS_LITERAL.findall(text))
        keys.update(RS_READ.findall(text))
    return {k for k in keys - RS_ACCOUNT_ONLY if not harness_key(k)}


def load_universe(checkout, issue_keys=()):
    config = (checkout / "telegram_archive/config.py").read_text(encoding="utf-8")
    python, kinds, suffixes = scan_python(config)
    sources = sorted((checkout / "rust/crates/ta-config/src").glob("*.rs"))
    rust = scan_rust(p.read_text(encoding="utf-8") for p in sources)
    for key in python | rust:
        bounds = BOUNDS.get(key, (None, None))
        kind = EXPLICIT_KINDS.get(key) or kinds.get(key) or Kind("generic")
        if bounds != (None, None) and kind.name in {"int", "float"}:
            kind = Kind(kind.name, kind.secret, kind.vocab, bounds)
        kinds[key] = kind
    return Universe(python, rust, set(issue_keys), suffixes, kinds)


def kind_of(universe, key):
    match = TG_ACCOUNT_RE.match(key)
    if match:
        suffix = match.group(2)
        if suffix in ACCOUNT_CREDENTIALS:
            name = ACCOUNT_CREDENTIALS[suffix]
            return Kind(name, True)
        if suffix == "SESSION_NAME":
            return Kind("session")
        if suffix == "CHAT_TYPES":
            return _vocab("vocab_csv", CHAT_TYPES | {"none"})
        return Kind("ids")
    if key in universe.kinds:
        return universe.kinds[key]
    return EXPLICIT_KINDS.get(key, Kind("generic"))


def is_env_key(universe, key):
    return bool(KEY_RE.fullmatch(key)) or key in universe.keys


def harness_key(key):
    return key in HARNESS_KEYS or key.startswith(HARNESS_PREFIXES)


def read_issue_keys(paths):
    """Key names from issue lists: one name per line, ``#`` comments allowed, no values."""
    keys = []
    for path in paths:
        for number, line in enumerate(Path(path).read_text(encoding="utf-8").splitlines(), 1):
            text = line.split("#", 1)[0].strip()
            if not text:
                continue
            if "=" in text or not ISSUE_KEY_RE.fullmatch(text):
                raise ValueError(f"{path}:{number}: expected one environment variable name, no value")
            keys.append(text)
    return sorted(set(keys))


# ---------------------------------------------------------------------------
# Extraction
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class Assignment:
    key: str
    value: str | None
    line: int
    quote: str = ""
    export: bool = False
    commented: bool = False
    comment: str = ""


@dataclass
class Combo:
    name: str
    source: str
    assignments: list
    transports: tuple = ("environ",)
    note: str = ""


@dataclass
class Extraction:
    combos: list = field(default_factory=list)
    templated: list = field(default_factory=list)
    skipped: list = field(default_factory=list)


ENV_LINE = re.compile(r"^(\s*)(#\s?)?\s*(export\s+)?([A-Za-z_][A-Za-z0-9_]*)=(.*)$")


def dotenv_value(raw):
    """Value, quote style and trailing comment of a dotenv right-hand side.

    The value follows the documented intent: ``KEY=  # note`` is empty. The
    comment is kept verbatim so the dotenv transport hands both loaders the
    line exactly as the example wrote it.
    """
    text = raw.lstrip(" \t")
    if text[:1] in {"'", '"'}:
        quote = text[0]
        out, i = [], 1
        while i < len(text):
            ch = text[i]
            if ch == quote:
                rest = text[i + 1 :]
                if rest.strip() and not rest.strip().startswith("#"):
                    return None, quote, ""
                return "".join(out), quote, rest if rest.strip() else ""
            if ch == "\\" and i + 1 < len(text) and text[i + 1] in {"\\", quote}:
                out.append(text[i + 1])
                i += 2
                continue
            out.append(ch)
            i += 1
        return None, quote, ""
    cut = re.search(r"\s#", raw)
    if cut:
        head = raw[: cut.start()].rstrip()
        return head.strip(), "", raw[len(head) :]
    return raw.strip(), "", ""


def parse_env_text(universe, text, *, comments=True):
    """Assignments in dotenv text, including commented ``# KEY=value`` examples."""
    found = []
    for number, line in enumerate(text.splitlines(), 1):
        match = ENV_LINE.match(line)
        if not match:
            continue
        _, hashmark, export, key, rest = match.groups()
        if hashmark and not comments:
            continue
        if not is_env_key(universe, key) or (hashmark and not KEY_RE.fullmatch(key) and key not in universe.keys):
            continue
        value, quote, comment = dotenv_value(rest)
        if value is None:
            continue
        found.append(Assignment(key, value, number, quote, bool(export), bool(hashmark), comment))
    return found


def runs(assignments):
    """Group commented assignments on consecutive lines."""
    groups, current = [], []
    for item in assignments:
        if not item.commented:
            continue
        if current and item.line != current[-1].line + 1:
            groups.append(current)
            current = []
        current.append(item)
    if current:
        groups.append(current)
    return groups


def env_combos(name, source, assignments, transports):
    base = [a for a in assignments if not a.commented]
    combos = []
    if base:
        combos.append(Combo(f"{name}#base", source, base, transports))
    for group in runs(assignments):
        variant = [Assignment(a.key, a.value, a.line, a.quote, a.export, False, a.comment) for a in group]
        combos.append(
            Combo(f"{name}#L{group[0].line}", source, base + variant, transports, "base plus commented example")
        )
    return combos


INTERPOLATION = re.compile(r"\$(?:(\$)|\{([A-Za-z_][A-Za-z0-9_]*)(?:(:?[-?+])([^}]*))?\}|([A-Za-z_][A-Za-z0-9_]*))")


class InterpolationError(ValueError):
    pass


def interpolate(value, context):
    """Compose interpolation with ``context`` as the project ``.env``; the host environment is empty."""

    def replace(match):
        dollar, name, operator, word, bare = match.groups()
        if dollar:
            return "$"
        name = name or bare
        present = name in context
        current = context.get(name, "")
        if operator in {":-", "-"}:
            usable = present and (current != "" or operator == "-")
            return current if usable else word
        if operator in {":?", "?"}:
            if not present or (operator == ":?" and current == ""):
                raise InterpolationError(name)
            return current
        if operator in {":+", "+"}:
            usable = present and (current != "" or operator == "+")
            return word if usable else ""
        return current

    return INTERPOLATION.sub(replace, value)


def yaml_scalar(raw):
    text = raw.strip()
    if not text:
        return None
    if text[0] == '"':
        end = text.rfind('"')
        body = text[1:end] if end > 0 else text[1:]
        return body.replace('\\"', '"').replace("\\\\", "\\")
    if text[0] == "'":
        end = text.rfind("'")
        body = text[1:end] if end > 0 else text[1:]
        return body.replace("''", "'")
    cut = re.search(r"\s#", text)
    return (text[: cut.start()] if cut else text).strip()


SERVICE = re.compile(r"^  ([A-Za-z0-9_.-]+):\s*$")
MAP_ENTRY = re.compile(r"^      ([A-Za-z_][A-Za-z0-9_]*):(?:\s+(.*))?$")
LIST_ENTRY = re.compile(r"^      -\s+([A-Za-z_][A-Za-z0-9_]*)(?:=(.*))?$")
DECOMMENT = re.compile(r"^(\s+)# ?")


def compose_services(text):
    """Services with image, env_file flag and environment entries; minimal YAML for compose files."""
    services, current, section = {}, None, None
    in_services = False
    for number, line in enumerate(text.splitlines(), 1):
        if line.startswith("#"):
            continue
        if re.match(r"^\S", line):
            in_services = line.startswith("services:")
            current = None
            continue
        if not in_services or not line.strip() or line.lstrip().startswith("#"):
            continue
        service = SERVICE.match(line)
        if service:
            current = services.setdefault(service.group(1), {"image": "", "env_file": False, "env": [], "line": number})
            section = None
            continue
        if current is None:
            continue
        if re.match(r"^    \S", line):
            key = line.strip().split(":", 1)[0]
            section = key
            if key == "image":
                current["image"] = line.split(":", 1)[1].strip()
            if key == "env_file":
                current["env_file"] = True
            continue
        if section != "environment":
            continue
        entry = MAP_ENTRY.match(line) or LIST_ENTRY.match(line)
        if entry:
            key, raw = entry.groups()
            value = None if raw is None else (yaml_scalar(raw) if entry.re is MAP_ENTRY else raw.strip())
            current["env"].append((key, value, number))
    return services


def compose_assignments(items, project):
    for key, value, line in items:
        if value is not None:
            yield Assignment(key, interpolate(value, project), line)
        elif key in project:
            # A bare Compose key forwards the project value, including an explicit empty string.
            yield Assignment(key, project[key], line)


def compose_combos(universe, source, text, dotenv_context):
    active = compose_services(text)
    decommented = compose_services("\n".join(DECOMMENT.sub(r"\1", line) for line in text.splitlines()))
    result = Extraction()
    for name, service in decommented.items():
        if "telegram-archive" not in service["image"]:
            result.skipped.append(f"{source}: service {name} is not a Telegram Archive image")
            continue
        commented_service = name not in active
        live = active.get(name, service)
        live_lines = {line for _, _, line in live["env"]}
        service["env"] = [e for e in service["env"] if is_env_key(universe, e[0])]
        variants = [] if commented_service else [e for e in service["env"] if e[2] not in live_lines]
        entries = service["env"] if commented_service else live["env"]
        label = f"compose:{name}" + (":commented" if commented_service else "")
        for context_name, context in (("bare", {}), ("dotenv-example", dotenv_context)):
            base = []
            if service["env_file"] and context:
                base.extend(Assignment(k, v, 0) for k, v in context.items())
            try:
                base.extend(compose_assignments(entries, context))
            except InterpolationError as missing:
                result.skipped.append(f"{source}: {label}:{context_name} needs {missing}")
                continue
            result.combos.append(Combo(f"{label}:{context_name}", source, base, ("environ",)))
            groups, current = [], []
            for entry in variants:
                if current and entry[2] != current[-1][2] + 1:
                    groups.append(current)
                    current = []
                current.append(entry)
            if current:
                groups.append(current)
            for group in groups:
                try:
                    extra = list(compose_assignments(group, context))
                except InterpolationError as missing:
                    result.skipped.append(f"{source}: {label}:{context_name}@L{group[0][2]} needs {missing}")
                    continue
                result.combos.append(
                    Combo(
                        f"{label}:{context_name}#L{group[0][2]}",
                        source,
                        base + extra,
                        ("environ",),
                        "commented entries",
                    )
                )
    return result


FENCE = re.compile(r"^\s*(```+|~~~+)\s*([A-Za-z0-9_+-]*)")
SHELL_LANGS = {"bash", "sh", "shell", "console", "zsh", "powershell", "ps1", "cmd", "bat"}
DOTENV_LANGS = {"", "env", "dotenv", "ini", "properties", "text", "txt", "conf"}
YAML_LANGS = {"yaml", "yml"}
YAML_LINE = re.compile(r"^(\s*)(#\s?)?\s*(?:-\s+)?([A-Z][A-Z0-9_]*)(?::\s*(.*)|=(.*))$")
INLINE = re.compile(r"`([^`\n]+)`")
INLINE_ASSIGNMENT = re.compile(r"^(?:export\s+)?([A-Z][A-Z0-9_]*)=(.*)$")


def shell_assignments(universe, line, number):
    try:
        words = shlex.split(line.rstrip().removesuffix("\\"), comments=True)
    except ValueError:
        return []
    found = []
    for i, word in enumerate(words):
        candidate = None
        if word in {"-e", "--env"} and i + 1 < len(words):
            candidate = words[i + 1]
        elif word.startswith("--env="):
            candidate = word[len("--env=") :]
        elif "=" in word and all(
            w == "export" or ("=" in w and KEY_RE.fullmatch(w.split("=", 1)[0])) for w in words[:i]
        ):
            candidate = word
        if candidate and "=" in candidate:
            key, value = candidate.split("=", 1)
            if is_env_key(universe, key):
                found.append(Assignment(key, value, number))
    return found


def markdown_combos(universe, source, text):
    result = Extraction()
    lines = text.splitlines()
    fence, lang, block, start = None, "", [], 0
    header = None
    for number, line in enumerate(lines, 1):
        opener = FENCE.match(line)
        if fence is None and opener:
            fence, lang, block, start = opener.group(1)[0] * 3, opener.group(2).lower(), [], number
            continue
        if fence is not None:
            if line.strip().startswith(fence):
                result.combos.extend(fenced_combos(universe, source, lang, block, start))
                fence = None
            else:
                block.append((number, line))
            continue
        for match in TEMPLATED_RE.finditer(line):
            result.templated.append(f"{source}:{number}: {match.group(0)[:-1]}")
        found = []
        for span in INLINE.findall(line):
            assignment = INLINE_ASSIGNMENT.match(span.strip())
            if assignment and is_env_key(universe, assignment.group(1)):
                value, quote, _ = dotenv_value(assignment.group(2))
                if value is not None:
                    found.append(Assignment(assignment.group(1), value, number, quote))
        if found:
            result.combos.append(Combo(f"md:{source}#L{number}", source, found))
        cells = [c.strip() for c in line.strip().strip("|").split("|")] if line.lstrip().startswith("|") else []
        if cells and "Variable" in cells[0] and any(c.startswith("Default") for c in cells):
            header = next(i for i, c in enumerate(cells) if c.startswith("Default"))
            continue
        if not cells:
            header = None
            continue
        if header is not None and len(cells) > header:
            keys = [k for k in INLINE.findall(cells[0]) if is_env_key(universe, k)]
            defaults = INLINE.findall(cells[header])
            if len(keys) == 1 and len(defaults) == 1 and re.fullmatch(r"`[^`]*`", cells[header]):
                assignment = Assignment(keys[0], defaults[0], number)
                result.combos.append(Combo(f"md:{source}#L{number}:default", source, [assignment]))
    return result


def fenced_combos(universe, source, lang, block, start):
    text = "\n".join(line for _, line in block)
    offset = block[0][0] - 1 if block else start
    if lang in YAML_LANGS:
        found = []
        for number, line in block:
            match = YAML_LINE.match(line)
            if not match:
                continue
            _, hashmark, key, colon, equals = match.groups()
            if not is_env_key(universe, key):
                continue
            value = yaml_scalar(colon or "") if equals is None else equals.strip()
            if value is not None:
                found.append(Assignment(key, value, number, commented=bool(hashmark)))
        return env_combos(f"md:{source}#L{start}", source, found, ("environ",))
    if lang in SHELL_LANGS:
        found = []
        for number, line in block:
            found.extend(shell_assignments(universe, line, number))
        return [Combo(f"md:{source}#L{start}", source, found)] if found else []
    if lang in DOTENV_LANGS:
        found = [
            Assignment(a.key, a.value, a.line + offset, a.quote, a.export, a.commented, a.comment)
            for a in parse_env_text(universe, text)
        ]
        return env_combos(f"md:{source}#L{start}", source, found, ("environ", "dotenv"))
    return []


SKIP_DIRS = {
    ".git",
    ".claude",
    ".beads",
    "target",
    "node_modules",
    ".venv",
    "venv",
    "site",
    "__pycache__",
    "vendor",
    "static",
}


EXAMPLE_ENV = re.compile(r"(?:.*[._-])?env\.(?:example|sample|template|dist)|(?:.*[._-])?(?:example|sample)\.env")
EXAMPLE_COMPOSE = re.compile(r"(?:docker-)?compose(?:[._-](?:example|sample))?\.ya?ml")


def tracked(checkout):
    """Files git tracks, so untracked notes and local secrets are never read; a plain walk without git."""
    try:
        proc = subprocess.run(
            ["git", "-C", str(checkout), "ls-files", "-z"], capture_output=True, timeout=30, check=True
        )
        return [checkout / name for name in proc.stdout.decode().split("\0") if name]
    except OSError, subprocess.SubprocessError:
        return [p for p in checkout.rglob("*") if p.is_file()]


def source_files(checkout):
    """Docs, READMEs, example env files and compose files. A real ``.env`` is never a source."""
    for path in sorted(tracked(checkout)):
        parts = set(path.relative_to(checkout).parts[:-1])
        if parts & SKIP_DIRS or not path.is_file():
            continue
        name = path.name
        example = EXAMPLE_ENV.fullmatch(name) or EXAMPLE_COMPOSE.fullmatch(name)
        if name.endswith(".md") or example:
            yield path


def extract(universe, checkout):
    result = Extraction()
    example = checkout / ".env.example"
    context = {}
    if example.is_file():
        context = {
            a.key: a.value for a in parse_env_text(universe, example.read_text(encoding="utf-8")) if not a.commented
        }
    for path in source_files(checkout):
        source = str(path.relative_to(checkout))
        text = path.read_text(encoding="utf-8", errors="replace")
        if path.name.endswith(".md"):
            part = markdown_combos(universe, source, text)
        elif path.name.endswith((".yml", ".yaml")):
            part = compose_combos(universe, source, text, context)
        else:
            part = Extraction(
                env_combos(f"env:{source}", source, parse_env_text(universe, text), ("environ", "dotenv"))
            )
        result.combos.extend(part.combos)
        result.templated.extend(part.templated)
        result.skipped.extend(part.skipped)
    return result


# ---------------------------------------------------------------------------
# Synthetic values
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class Synthetic:
    text: str
    secret: bool
    shape: str


def seed(*parts):
    return int(hashlib.sha256("\0".join(parts).encode()).hexdigest()[:12], 16)


def digest(text):
    return hashlib.sha256(text.encode()).hexdigest()[:12]


INT_RE = re.compile(r"^([+-]?)(0*)(\d+(?:_\d+)*)$")
FLOAT_RE = re.compile(r"^[+-]?(?:\d+\.\d*|\.\d+|\d+)$")


def digits(n, count, first_nonzero=True):
    out = []
    for i in range(count):
        n, d = divmod(n * 7 + 13 + i, 10)
        out.append(str(d if d or not (first_nonzero and i == 0) else 1 + n % 9))
    return "".join(out)


def synth_int(text, bounds, s):
    match = INT_RE.match(text)
    sign, zeros, body = match.groups()
    value = int(text.replace("_", ""))
    lo, hi = bounds
    magnitude = len(body.replace("_", ""))
    if lo is not None and value < lo:
        if value < 0:
            new = min(lo - 1, -(1 + s % 9))
        elif value == 0:
            new = 0
        else:
            new = max(1, lo - 1 - s % max(1, lo - 1))
        shape = "int-below"
    elif lo is not None and value == lo:
        new, shape = lo, "int-at-min"
    elif hi is not None and value == hi:
        new, shape = hi, "int-at-max"
    elif hi is not None and value > hi:
        new, shape = hi + 1 + s % 97, "int-above"
    elif lo is not None and hi is not None:
        new, shape = lo + 1 + s % max(1, hi - lo - 1), "int-inside"
    elif value == 0:
        new, shape = 0, "int-zero"
    else:
        new = int(digits(s, magnitude))
        if lo is not None and new <= lo:
            new = lo + 1
        new = -new if value < 0 else new
        shape = "int-negative" if value < 0 else "int-positive"
    if bounds == (4, 512) and lo <= value <= hi:
        member = value in PART_SIZES
        pool = [v for v in range(lo, hi + 1) if (v in PART_SIZES) == member and v not in {lo, hi}]
        new, shape = (
            (value, shape) if value in {lo, hi} else (pool[s % len(pool)], shape + ("-valid" if member else "-snap"))
        )
    out = str(abs(new))
    if "_" in body and len(out) > 3:
        out = f"{int(out):_}"
    prefix = "-" if new < 0 or (new == 0 and sign == "-") else ("+" if sign == "+" else "")
    return prefix + zeros + out, shape


def synth_float(text, bounds, s):
    if INT_RE.match(text):
        return synth_int(text, bounds, s)
    value = float(text)
    decimals = len(text.split(".", 1)[1]) if "." in text else 0
    lo, hi = bounds
    if lo is not None and value < lo:
        new, shape = lo - 0.5, "float-below"
    elif lo is not None and value == lo:
        new, shape = lo, "float-at-min"
    elif value == 0:
        new, shape = 0.0, "float-zero"
    else:
        new = (s % 900 + 100) / 100
        if lo is not None and new <= lo:
            new = lo + 1
        new = -new if value < 0 else new
        shape = "float-negative" if value < 0 else "float-positive"
    out = f"{new:.{max(decimals, 1)}f}"
    if text.startswith(".") and out.startswith("0."):
        out = out[1:]
    if text.endswith(".") and decimals == 0:
        out = out.split(".")[0] + "."
    return (("+" if text.startswith("+") and new >= 0 else "") + out), shape


def placeholder(s, word="placeholder"):
    return f"{word}_{digits(s, 4)}"


def synth_ids(text, s, allow_none=True):
    tokens = text.split(",")
    out, forms = [], []
    for i, token in enumerate(tokens):
        lead = token[: len(token) - len(token.lstrip())]
        trail = token[len(token.rstrip()) :]
        core = token.strip()
        n = seed(str(s), str(i))
        if not core:
            out.append(token)
            forms.append("empty")
        elif allow_none and core.lower() == "none":
            out.append(token)
            forms.append("none")
        elif INT_RE.match(core):
            body = core.lstrip("+-").replace("_", "")
            if core.startswith("-100") and len(body) >= 13:
                new, form = "-100" + digits(n, len(body) - 3), "marked"
            elif core.startswith("-"):
                new, form = "-" + digits(n, len(body)), "negative"
            else:
                new, form = digits(n, len(body)), "bare"
            out.append(lead + new + trail)
            forms.append(form)
        else:
            out.append(lead + placeholder(n, "notanid") + trail)
            forms.append("invalid")
    return ",".join(out), "ids:" + "+".join(sorted(set(forms)))


def synth_segments(text, s, prefix):
    parts = text.split("/")
    out = []
    for i, part in enumerate(parts):
        out.append(part if part in {"", ".", "..", "~"} else f"{prefix}{digits(seed(str(s), str(i)), 3)}")
    return "/".join(out)


def synth_path(text, s):
    if text.startswith("/"):
        return ROOT_TOKEN + synth_segments(text, s, "p"), "path-absolute"
    if re.match(r"^[A-Za-z]:[\\/]", text) or "\\" in text:
        return placeholder(s, "windowspath"), "path-windows"
    return synth_segments(text, s, "p"), "path-relative"


IPV4 = re.compile(r"^\d{1,3}(?:\.\d{1,3}){3}$")
URL_RE = re.compile(r"^([A-Za-z][A-Za-z0-9+.-]*)://([^/?#]*)(.*)$", re.S)


def synth_host(host, s):
    if not host or host == "localhost":
        return host, "host-" + (host or "empty")
    if IPV4.match(host):
        return f"192.0.2.{s % 250 + 1}", "host-ipv4"
    if host.startswith("["):
        closed = "]" in host
        return f"[2001:db8::{s % 65535:x}" + ("]" if closed else ""), "host-ipv6" if closed else "host-ipv6-unclosed"
    if ":" in host:
        return f"2001:db8::{s % 65535:x}", "host-ipv6-bare"
    return f"h{digits(s, 3)}.example.invalid", "host-name"


def synth_url(text, s, path_prefix="p"):
    match = URL_RE.match(text)
    if not match:
        return placeholder(s, "notaurl"), "url-invalid"
    scheme, authority, rest = match.groups()
    userinfo = ""
    if "@" in authority:
        info, authority = authority.rsplit("@", 1)
        userinfo = f"u{digits(s, 2)}" + (f":p{digits(s + 1, 2)}" if ":" in info else "") + "@"
    host, port = authority, None
    if authority.startswith("[") and "]" in authority:
        end = authority.index("]") + 1
        host, port = authority[:end], authority[end:]
    elif authority.count(":") == 1:
        host, port = authority.split(":")
        port = ":" + port
    new_host, host_shape = synth_host(host, s)
    if port:
        number = port[1:]
        if number.isdigit():
            port = ":" + synth_int(number, (1, 65535), s)[0]
    out_rest = ""
    path = re.split(r"[?#]", rest, maxsplit=1)[0]
    if path:
        out_rest += synth_segments(path, s, path_prefix)
    if "?" in rest:
        out_rest += f"?q{digits(s, 2)}=v"
    if "#" in rest:
        out_rest += "#f"
    return f"{scheme}://{userinfo}{new_host}{port or ''}{out_rest}", f"url-{scheme.lower()}-{host_shape}"


def synth_cron(text, s):
    fields = text.split()
    if len(fields) != 5 or not all(re.fullmatch(r"[0-9*/,\-?LW#A-Za-z]+", f) for f in fields):
        return "not a cron " + digits(s, 2), "cron-invalid"
    ranges = ((0, 59), (0, 23), (1, 28), (1, 12), (0, 6))
    out = []
    for i, (part, (lo, hi)) in enumerate(zip(fields, ranges, strict=True)):
        out.append(
            re.sub(
                r"\d+", lambda m, i=i, lo=lo, hi=hi: str(lo + seed(str(s), str(i), m.group(0)) % (hi - lo + 1)), part
            )
        )
    return " ".join(out), "cron"


def synth_headers(text, s):
    try:
        parsed = json.loads(text)
    except json.JSONDecodeError:
        return '{"X-Synthetic": ', "headers-invalid-json"
    if isinstance(parsed, dict):
        out = {}
        for i, (k, v) in enumerate(parsed.items()):
            out[k] = f"hv{digits(seed(str(s), str(i)), 3)}" if isinstance(v, str) else v
        shape = "headers-object" if all(isinstance(v, str) for v in parsed.values()) else "headers-nonstring"
        return json.dumps(out), shape
    return json.dumps([] if isinstance(parsed, list) else 1), "headers-not-object"


def synth_mtsecret(text, s):
    lower = text.lower()
    prefix = text[:2] if lower[:2] in {"dd", "ee"} and len(text) > 32 else ""
    body = text[len(prefix) :]
    if not re.fullmatch(r"[0-9A-Fa-f]+", body or "x"):
        return placeholder(s, "nothex"), "mtsecret-invalid"
    new = hashlib.sha256(f"mt{s}".encode()).hexdigest()
    while len(new) < len(body):
        new += new
    new = new[: len(body)]
    if body.isupper():
        new = new.upper()
    return prefix + new, f"mtsecret-{len(body)}hex" + ("-" + lower[:2] if prefix else "")


def synth_value(kind, text, s):
    name = kind.name
    if name in {"vocab"}:
        return (text, "vocab") if text.lower() in kind.vocab else (placeholder(s, "unknown"), "vocab-unknown")
    if name in {"vocab_csv"}:
        out, shapes = [], set()
        for i, token in enumerate(text.split(",")):
            core = token.strip()
            known = not core or core.lower() in kind.vocab
            out.append(token if known else token.replace(core, placeholder(seed(str(s), str(i)), "unknown")))
            shapes.add("known" if known else "unknown")
        return ",".join(out), "vocab-csv:" + "+".join(sorted(shapes))
    if name == "mime_csv":
        out, shapes = [], set()
        for i, token in enumerate(text.split(",")):
            core = token.strip()
            ok = not core or re.fullmatch(r"[A-Za-z0-9!#$&^_.+*-]+/[A-Za-z0-9!#$&^_.+*-]+(\s*;.*)?", core)
            out.append(token if ok else token.replace(core, placeholder(seed(str(s), str(i)), "notamime")))
            shapes.add("mime" if ok else "other")
        return ",".join(out), "mime-csv:" + "+".join(sorted(shapes))
    if name == "bool" or (name == "generic" and text.lower() in BOOL_WORDS):
        return (text, "bool") if text.lower() in BOOL_WORDS else (placeholder(s, "notabool"), "bool-invalid")
    if name in {"int", "float", "generic", "api_id"} and text.lower() in {"nan", "inf", "-inf", "+inf", "infinity"}:
        return text, "float-nonfinite"
    if name == "int" or (name == "generic" and INT_RE.match(text)):
        if INT_RE.match(text):
            return synth_int(text, kind.bounds, s)
        if FLOAT_RE.match(text):
            return synth_float(text, (None, None), s)[0], "int-invalid-decimal"
        return placeholder(s), "int-invalid-text"
    if name == "float" or (name == "generic" and FLOAT_RE.match(text)):
        if FLOAT_RE.match(text):
            return synth_float(text, kind.bounds, s)
        return placeholder(s), "float-invalid-text"
    if name == "ids":
        return synth_ids(text, s)
    if name == "api_id":
        if INT_RE.match(text):
            body = text.lstrip("+-").replace("_", "")
            return ("-" if text.startswith("-") else "") + digits(s, max(5, len(body))), "api-id-int"
        return placeholder(s, "placeholder_api_id"), "api-id-placeholder"
    if name == "api_hash":
        if re.fullmatch(r"[0-9a-fA-F]{32}", text):
            return hashlib.sha256(f"hash{s}".encode()).hexdigest()[:32], "api-hash-hex32"
        return placeholder(s, "placeholder_api_hash"), "api-hash-placeholder"
    if name == "phone":
        count = len(re.sub(r"\D", "", text))
        if count >= 5 and re.fullmatch(r"\+?[\d\s()-]+", text):
            body = ("1555010" + digits(s, 8))[: max(count, 7)]
            return ("+" if text.startswith("+") else "") + body, "phone-digits"
        return placeholder(s, "placeholder_phone"), "phone-placeholder"
    if name == "label":
        return f"label{digits(s, 3)}", "label"
    if name == "session":
        return synth_segments(text, s, "session"), "session" + ("-path" if "/" in text else "")
    if name == "path" or (name == "generic" and (text.startswith("/") or text.startswith("./"))):
        return synth_path(text, s)
    if name == "topics":
        out, shapes = [], set()
        for i, token in enumerate(text.split(",")):
            core = token.strip()
            n = seed(str(s), str(i))
            if not core:
                out.append(token)
                continue
            chat, sep, topic = core.partition(":")
            if sep and INT_RE.match(chat.strip()) and INT_RE.match(topic.strip()):
                new_chat = synth_ids(chat.strip(), n, allow_none=False)[0]
                out.append(token.replace(core, f"{new_chat}:{digits(n + 1, len(topic.strip()))}"))
                shapes.add("pair")
            else:
                out.append(token.replace(core, placeholder(n, "notatopic")))
                shapes.add("invalid")
        return ",".join(out), "topics:" + "+".join(sorted(shapes))
    if name in {"url", "dburl"} or (name == "generic" and URL_RE.match(text)):
        return synth_url(text, s, "db" if name == "dburl" else "p")
    if name == "host":
        if URL_RE.match(text):
            return synth_url(text, s)
        return synth_host(text, s)
    if name == "headers":
        return synth_headers(text, s)
    if name == "whsec":
        if text.startswith("whsec_"):
            return "whsec_" + hashlib.sha256(f"wh{s}".encode()).hexdigest()[:32], "whsec-prefixed"
        return placeholder(s, "secret"), "whsec-unprefixed"
    if name == "mtsecret":
        return synth_mtsecret(text, s)
    if name == "tz":
        return (text, "tz-known") if text in known_zones() else ("Synthetic/Unknown_Zone", "tz-unknown")
    if name == "cron":
        return synth_cron(text, s)
    if name == "contact":
        if text.lower().startswith("mailto:"):
            return f"mailto:contact{digits(s, 3)}@example.invalid", "contact-mailto"
        if URL_RE.match(text):
            return synth_url(text, s)
        return placeholder(s, "contact"), "contact-other"
    if name == "lang":
        return (text, "lang-code") if re.fullmatch(r"[A-Za-z]{2,3}", text) else ("xx", "lang-other")
    if name == "text_csv":
        out = [
            t if not t.strip() else t.replace(t.strip(), f"word{digits(seed(str(s), str(i)), 3)}")
            for i, t in enumerate(text.split(","))
        ]
        return ",".join(out), "text-csv"
    if name == "secret":
        return f"synthetic-secret-{digits(s, 6)}", "secret"
    return f"synthetic-{digits(s, 6)}", "text"


_ZONES = None


def known_zones():
    global _ZONES
    if _ZONES is None:
        import zoneinfo

        _ZONES = frozenset(zoneinfo.available_timezones())
    return _ZONES


def synthesize(universe, key, original):
    """A synthetic value with the same shape as ``original``; ``None`` stays unset."""
    kind = kind_of(universe, key)
    core = original.strip()
    if core == "":
        return Synthetic(original, False, "blank" if original else "empty")
    lead = original[: len(original) - len(original.lstrip())]
    trail = original[len(original.rstrip()) :]
    text, shape = synth_value(kind, core, seed(key, original))
    if "${" in original:
        shape += "+had-interpolation"
    return Synthetic(lead + text + trail, kind.secret, shape)


# Values swept for every key named in an issue list. All are synthetic.
ISSUE_VALUES = {
    "empty": "",
    "blank": "   ",
    "true": "true",
    "false": "false",
    "one": "1",
    "zero": "0",
    "negative": "-1",
    "padded": " 7 ",
    "underscore": "1_000",
    "word": "synthetic",
    "decimal": "1.5",
    "nan": "nan",
    "huge": "99999999999999999999",
    "fullwidth": "１２",
    "csv": "1, 2",
    "none": "none",
    "url": "https://h1.example.invalid/p",
    "path": ROOT_TOKEN + "/issue",
}


# ---------------------------------------------------------------------------
# Cases
# ---------------------------------------------------------------------------


@dataclass
class Case:
    name: str
    sources: list
    transport: str
    env: dict
    quotes: dict = field(default_factory=dict)
    comments: dict = field(default_factory=dict)
    exports: set = field(default_factory=set)
    shapes: dict = field(default_factory=dict)
    dropped: list = field(default_factory=list)
    harness: list = field(default_factory=list)
    skip: str = ""


def issue_groups(path):
    """Accept sets of names only, never pasted issue values or arbitrary process settings."""
    groups = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(groups, list) or not groups:
        raise ValueError("expected at least one issue group")
    for group in groups:
        if (
            not isinstance(group, list)
            or not group
            or not all(isinstance(key, str) and ISSUE_KEY_RE.fullmatch(key) and not harness_key(key) for key in group)
        ):
            raise ValueError("issue groups must contain only configuration names")
    return groups


def issue_example(universe, key):
    samples = {
        "TELEGRAM_PHONE": "+12025550111",
        "TELEGRAM_API_ID": "123456",
        "TELEGRAM_API_HASH": "a" * 32,
        "BACKUP_PATH": "/data/backups",
        "SESSION_DIR": "/data/session",
        "DATABASE_DIR": "/data/db",
        "DATABASE_PATH": "/data/db/archive.db",
        "DB_PATH": "/data/db/archive.db",
        "DATABASE_URL": "postgresql://demo:sample@demo.invalid:5432/archive",
        "DB_TYPE": "postgresql",
        "POSTGRES_PORT": "5432",
        "DELETION_MODE": "soft",
        "LOG_LEVEL": "info",
        "PUSH_NOTIFICATIONS": "basic",
        "VIEWER_TIMEZONE": "UTC",
        "SCHEDULE": "0 3 * * *",
        "EVENT_WEBHOOK_METHOD": "post",
        "EVENT_WEBHOOK_EVENTS": "message_edited",
        "EVENT_WEBHOOK_HEADERS": '{"X-Test": "sample"}',
        "EVENT_WEBHOOK_URL": "https://notify.invalid/hooks",
        "CHAT_TYPES": "private,groups",
        "VAPID_CONTACT": "mailto:example@example.invalid",
        "STATS_CALCULATION_HOUR": "7",
        "CORS_ORIGINS": "https://demo.invalid",
        "AUTH_PROXY_DEFAULT_ACCESS": "none",
        "AUTH_PROXY_HEADER": "X-Viewer",
        "AUTH_SESSION_DAYS": "3",
    }
    kind = kind_of(universe, key)
    fallback = {"int": "3", "float": "3.5", "bool": "true", "ids": "13,-24"}.get(kind.name, "example")
    if key.endswith("CHAT_IDS"):
        fallback = "13,-24"
    return synthesize(universe, key, samples.get(key, fallback))


def grouped_cases(universe, groups, transports):
    for index, group in enumerate(groups, 1):
        for transport in transports:
            case = Case(f"group:{index}:{transport}", ["public issue key combination"], transport, {})
            for key in group:
                value = issue_example(universe, key)
                case.env[key] = value
                case.shapes[key] = value.shape
            finish(case)
            yield case


def build_cases(universe, extraction, transports=("environ", "dotenv")):
    cases, seen = [], {}
    for combo in extraction.combos:
        for transport in combo.transports:
            if transport not in transports:
                continue
            case = Case(combo.name + ("" if transport == "environ" else "@dotenv"), [combo.source], transport, {})
            for a in combo.assignments:
                if a.value is None:
                    continue
                if harness_key(a.key):
                    case.dropped.append(a.key)
                    continue
                synthetic = synthesize(universe, a.key, a.value)
                case.env[a.key] = synthetic
                case.quotes[a.key] = a.quote
                case.comments[a.key] = a.comment
                if a.export:
                    case.exports.add(a.key)
                case.shapes[a.key] = synthetic.shape
            if not case.env:
                continue
            finish(case)
            signature = (transport, tuple(sorted((k, v.text) for k, v in case.env.items())))
            if signature in seen:
                seen[signature].sources.append(f"{combo.source} ({combo.name})")
                continue
            seen[signature] = case
            cases.append(case)
    for key in sorted(universe.issue):
        for label, value in ISSUE_VALUES.items():
            kind = kind_of(universe, key)
            synthetic = Synthetic(value, kind.secret, f"issue-{label}")
            case = Case(f"issue:{key}:{label}", ["issue key list"], "environ", {key: synthetic}, shapes={key: label})
            finish(case)
            cases.append(case)
    return cases


def finish(case):
    if "BACKUP_PATH" not in case.env:
        case.env["BACKUP_PATH"] = Synthetic(ROOT_TOKEN + "/backups", False, "harness")
        case.harness.append("BACKUP_PATH")


def resolved_env(case, root):
    return {k: v.text.replace(ROOT_TOKEN, str(root)) for k, v in case.env.items()}


def python_paths(env, root):
    """Directories Python's Config would create, resolved lexically with ``root`` as cwd."""

    def absolute(path):
        return os.path.normpath(os.path.join(root, path))

    backup = absolute(env.get("BACKUP_PATH", "/data/backups"))
    session = (
        absolute(env["SESSION_DIR"])
        if "SESSION_DIR" in env
        else absolute(os.path.join(os.path.dirname(backup.rstrip("/\\")), "session"))
    )
    if env.get("DATABASE_PATH"):
        database = absolute(env["DATABASE_PATH"])
    elif env.get("DATABASE_DIR"):
        database = absolute(os.path.join(env["DATABASE_DIR"], "telegram_backup.db"))
    elif env.get("DB_PATH"):
        database = absolute(env["DB_PATH"])
    else:
        database = os.path.join(backup, "telegram_backup.db")
    return [backup, session, os.path.dirname(database), os.path.join(backup, "media")]


def unsafe_paths(case, jail):
    """Refuse a case whose directories would land outside the scratch jail."""
    root = jail / "w"
    env = resolved_env(case, root)
    for path in python_paths(env, str(root)):
        if not (path == str(jail) or path.startswith(str(jail) + os.sep)):
            return "a configured directory resolves outside the scratch directory"
    return ""


def refs_table(case, root):
    """Synthetic secret values and the forms each loader may derive from them."""
    table = {}
    for key, synthetic in sorted(case.env.items()):
        if not synthetic.secret or not synthetic.text.strip():
            continue
        text = synthetic.text.replace(ROOT_TOKEN, str(root))
        forms = {text, text.strip(), text.strip().lower(), text.strip().lower()[-32:]}
        if INT_RE.match(text.strip()):
            forms.add(str(int(text.strip().replace("_", ""))))
        forms.update(part.strip() for part in text.split(","))
        if key == "EVENT_WEBHOOK_HEADERS":
            try:
                forms.update(v for v in json.loads(text).values() if isinstance(v, str))
            except json.JSONDecodeError, AttributeError:
                pass
        for i, form in enumerate(sorted(f for f in forms if f)):
            table.setdefault(form, f"{key}.{i}")
    return table


def render_dotenv(case, root):
    lines = []
    for key, value in resolved_env(case, root).items():
        quote = case.quotes.get(key, "")
        if quote == "'":
            body = "'" + value.replace("\\", "\\\\").replace("'", "\\'") + "'"
        elif quote == '"' or (not quote and (value != value.strip() or " #" in value or "\n" in value)):
            body = '"' + value.replace("\\", "\\\\").replace('"', '\\"') + '"'
        else:
            body = value
        lines.append(("export " if key in case.exports else "") + f"{key}={body}{case.comments.get(key, '')}")
    return "\n".join(lines) + "\n"


# ---------------------------------------------------------------------------
# Probes
# ---------------------------------------------------------------------------


@dataclass
class Run:
    projection: dict | None
    created: tuple
    invalid: str = ""


BASE_ENV = {"PATH": "/usr/bin:/bin", "LANG": "en_US.UTF-8", "TZ": "UTC", "NO_COLOR": "1"}


def sandbox(argv, jail, checkout):
    """No network, writes only in the case directory, and no real .env on the checkout's discovery path."""
    if sys.platform != "darwin":
        return argv
    homes = [checkout / "telegram_archive", checkout, *checkout.parents]
    hidden = " ".join(f'(literal "{d / ".env"}")' for d in homes)
    profile = (
        "(version 1)(allow default)(deny network*)(deny file-write*)"
        f'(allow file-write* (subpath "{jail}") (subpath "/dev"))'
        f"(deny file-read* {hidden})"
    )
    return ["/usr/bin/sandbox-exec", "-p", profile, *argv]


def snapshot(jail, exact, trees):
    """Entries the loader created, relative to the jail, without the harness's own files."""
    out = []
    for path in sorted(jail.rglob("*")):
        rel = str(path.relative_to(jail))
        if rel in exact or any(rel == t or rel.startswith(t + "/") for t in trees):
            continue
        out.append(rel + ("/" if path.is_dir() else ""))
    return tuple(out)


def invoke(side, case, jail, candidate, python, checkout, known, use_sandbox=True):
    if jail.exists():
        shutil.rmtree(jail)
    root = jail / "w"
    root.mkdir(parents=True)
    exact, trees = {"w"}, set()
    env = {**BASE_ENV, "HOME": str(root), "TMPDIR": str(root)}
    if case.transport == "environ":
        env.update(resolved_env(case, root))
        env["PYTHON_DOTENV_DISABLED"] = "1"
    else:
        (jail / ".env").write_text(render_dotenv(case, root), encoding="utf-8")
        exact.add(".env")
    request = {
        "root": str(root),
        "jail": str(jail),
        "refs": refs_table(case, root),
        "known": sorted(known),
        "transport": case.transport,
        "dotenv": str(jail / ".env"),
    }
    if side == "rust":
        executable = candidate
        if case.transport == "dotenv":
            # ta-config looks for .env beside the telegram_archive package that
            # holds the executable, so give the copy its own package marker.
            (jail / "telegram_archive").mkdir()
            (jail / "telegram_archive/config.py").write_text("", encoding="utf-8")
            (jail / "bin").mkdir()
            executable = jail / "bin" / candidate.name
            shutil.copy2(candidate, executable)
            trees.update({"telegram_archive", "bin"})
        argv = [str(executable)]
    else:
        argv = [str(python), "-I", "-B", "-X", "utf8", str(HERE), "--child", str(checkout)]
    if use_sandbox:
        argv = sandbox(argv, jail, checkout)
    try:
        proc = subprocess.run(
            argv, cwd=root, env=env, input=json.dumps(request).encode(), capture_output=True, timeout=TIMEOUT
        )
    except subprocess.TimeoutExpired:
        return Run(None, (), f"{side} probe timed out")
    created = snapshot(jail, exact, trees)
    if proc.returncode != 0:
        return Run(None, created, f"{side} probe exited {proc.returncode} ({len(proc.stderr)} stderr bytes withheld)")
    try:
        projection = json.loads(proc.stdout)
    except json.JSONDecodeError:
        return Run(None, created, f"{side} probe printed no JSON")
    if not isinstance(projection, dict) or projection.get("outcome") not in {"ok", "error"}:
        reason = projection.get("reason", "") if isinstance(projection, dict) else ""
        return Run(None, created, f"{side} probe failed {reason}".strip())
    if projection["outcome"] == "error":
        names = projection["error"].get("names", [])
        projection["error"]["names"] = sorted(
            {n for n in names if n in known or TG_ACCOUNT_RE.match(n.replace("*", "X"))}
        )
    return Run(projection, created)


# ---------------------------------------------------------------------------
# Python child
# ---------------------------------------------------------------------------

NAME_TOKEN = re.compile(r"TG_ACCOUNT_\d+_\*|[A-Z][A-Z0-9]*(?:_[A-Z0-9*]+)+")


def error_names(message, known):
    # The reference names this setting in prose. Do not parse its rejected value.
    if message.startswith("Invalid chat types: "):
        return ["CHAT_TYPES"]
    # Everything after this sentence is a list of valid examples. Those
    # suffixes do not identify other settings that failed validation.
    if message.startswith("Unrecognized account variable '"):
        message = message.partition("'. Expected TG_ACCOUNT_")[0]
    names = set()
    for token in NAME_TOKEN.findall(message):
        if token in known or TG_ACCOUNT_RE.match(token.replace("*", "X")):
            names.add(token)
    return sorted(names)


class Projector:
    def __init__(self, root, jail, refs):
        self.root, self.jail, self.refs = root, jail, refs

    def secret(self, value):
        if value is None:
            return None
        value = str(value)
        if value == "":
            return ""
        if value in self.refs:
            return {"ref": self.refs[value]}
        return {"other": len(value)}

    def path(self, value):
        for base, label in ((self.root, ROOT_TOKEN), (self.jail, "{JAIL}")):
            if value == base:
                return label
            if value.startswith(base + "/"):
                return label + value[len(base) :]
        return {"outside": os.path.isabs(value)}


FILTER_FIELDS = (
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
    "global_include_folder_ids",
    "private_include_folder_ids",
    "groups_include_folder_ids",
    "channels_include_folder_ids",
)


def python_filters(f):
    out = {name: sorted(getattr(f, name)) for name in FILTER_FIELDS}
    out["chat_types"] = list(f.chat_types)
    out["whitelist_mode"] = len(f.chat_ids) > 0
    out["has_folder_include_filters"] = bool(
        f.global_include_folder_ids
        or f.private_include_folder_ids
        or f.groups_include_folder_ids
        or f.channels_include_folder_ids
    )
    return out


def python_projection(c, module, p):
    """The Python twin of ``config_probe.rs``. Keep field names and types in step."""
    try:
        c.validate_credentials()
        credentials = "ok"
    except ValueError:
        credentials = "error"
    settings = c.telegram_proxy
    proxy = None
    if settings is not None:
        proxy = {
            "type": settings["proxy_type"],
            "addr": p.secret(settings["addr"]),
            "port": settings["port"],
            "rdns": settings.get("rdns"),
            "username": p.secret(settings.get("username")),
            "password": p.secret(settings.get("password")),
            "secret": p.secret(settings.get("secret")),
        }
    level = c.log_level
    accounts = []
    for a in c.accounts:
        accounts.append(
            {
                "index": a.index,
                "api_id": p.secret(a.api_id),
                "api_hash": p.secret(a.api_hash),
                "phone": p.secret(a.phone),
                "label": p.secret(a.label),
                "session_name": a.session_name,
                "session_path": p.path(a.session_path),
                "filters": python_filters(c.account_filters[a.index]),
            }
        )
    return {
        "outcome": "ok",
        "credentials": credentials,
        "api_id": p.secret(c.api_id),
        "api_hash": p.secret(c.api_hash),
        "phone": p.secret(c.phone),
        "paths": {
            "backup_path": p.path(c.backup_path),
            "media_path": p.path(c.media_path),
            "database_path": p.path(c.database_path),
            "session_dir": p.path(c.session_dir),
            "session_path": p.path(c.session_path),
        },
        "session_name": c.session_name,
        "accounts": accounts,
        "indexed_accounts": c._indexed_accounts,
        "telegram_proxy": proxy,
        "telegram_device_model": p.secret(c.telegram_device_model),
        "log_level": level
        if isinstance(level, int) and not isinstance(level, bool)
        else {"type": type(level).__name__},
        "log_chat_titles": c.log_chat_titles,
        "media": {
            "download_media": c.download_media,
            "max_media_size_mb": c.max_media_size_mb,
            "download_media_types": sorted(c.download_media_types),
            "download_document_mime_types": sorted(c.download_document_mime_types),
            "download_document_mime_extensions": sorted(c.download_document_mime_extensions),
            "download_chat_description": c.download_chat_description,
            "media_open_cmd": p.secret(c.media_open_cmd),
            "media_open_path_cmd": p.secret(c.media_open_path_cmd),
            "download_timeout_seconds": c.download_timeout_seconds,
            "media_flood_sleep_threshold": c.media_flood_sleep_threshold,
            "dialog_flood_sleep_threshold": c.dialog_flood_sleep_threshold,
            "max_filename_bytes": c.max_filename_bytes,
            "max_media_download_attempts": c.max_media_download_attempts,
            "parallel_download_enabled": c.parallel_download_enabled,
            "parallel_download_min_size_mb": c.parallel_download_min_size_mb,
            "parallel_download_connections": c.parallel_download_connections,
            "parallel_download_part_size_kb": c.parallel_download_part_size_kb,
            "skip_media_delete_existing": c.skip_media_delete_existing,
            "download_youtube_videos": c.download_youtube_videos,
            "youtube_videos_delete_existing": c.youtube_videos_delete_existing,
        },
        "batch_size": c.batch_size,
        "checkpoint_interval": c.checkpoint_interval,
        "database_timeout": c.database_timeout,
        "filters": python_filters(c),
        "whitelist_resolve_dialog_limit": c.whitelist_resolve_dialog_limit,
        "exclude_delete_existing": c.exclude_delete_existing,
        "skip_topic_ids": [[chat, sorted(topics)] for chat, topics in sorted(c.skip_topic_ids.items())],
        "sync": {
            "enabled": c.sync_deletions_edits,
            "days": c.sync_deletions_edits_days,
            "older_per_run": c.sync_deletions_edits_older_per_run,
            "window": module.sync_deletions_edits_window(c),
            "older_budget": module.sync_deletions_edits_older_budget(c),
        },
        "verify_media": c.verify_media,
        "fill_gaps": c.fill_gaps,
        "gap_threshold": c.gap_threshold,
        "listener": {
            "enable_listener": c.enable_listener,
            "schedule": c.schedule,
            "listen_edits": c.listen_edits,
            "listen_deletions": c.listen_deletions,
            "deletion_mode": c.deletion_mode,
            "listen_new_messages": c.listen_new_messages,
            "listen_new_messages_media": c.listen_new_messages_media,
            "listen_chat_actions": c.listen_chat_actions,
            "listen_reactions": c.listen_reactions,
            "reaction_debounce_seconds": c.reaction_debounce_seconds,
            "reaction_resweep_days": c.reaction_resweep_days,
            "reaction_resweep_max_per_chat": c.reaction_resweep_max_per_chat,
            "reaction_resweep_batch_delay_seconds": c.reaction_resweep_batch_delay_seconds,
            "mass_operation_threshold": c.mass_operation_threshold,
            "mass_operation_window_seconds": c.mass_operation_window_seconds,
            "mass_operation_buffer_delay": c.mass_operation_buffer_delay,
        },
        "event_webhook": {
            "enabled": c.event_webhook_enabled,
            "url": p.secret(c.event_webhook_url),
            "method": c.event_webhook_method,
            "headers": {k: p.secret(v) for k, v in c.event_webhook_headers.items()},
            "events": sorted(c.event_webhook_events),
            "chat_ids": sorted(c.event_webhook_chat_ids),
            "body_template": p.secret(c.event_webhook_body_template),
        },
        "transcription": {
            "enabled": c.transcription_enabled,
            "url": p.secret(c.transcription_url),
            "api_key": p.secret(c.transcription_api_key),
            "preset": c.transcription_preset,
            "provider": c.transcription_provider,
            "model": p.secret(c.transcription_model),
            "hotwords": [p.secret(w) for w in c.transcription_hotwords],
            "types": sorted(c.transcription_types),
            "max_seconds": c.transcription_max_seconds,
            "max_upload_mb": c.transcription_max_upload_mb,
            "max_upload_mb_set": c.transcription_max_upload_mb_set,
            "language": p.secret(c.transcription_language),
            "diarize": c.transcription_diarize,
            "callback_url": p.secret(c.transcription_callback_url),
            "webhook_secret": p.secret(c.transcription_webhook_secret),
            "backfill_per_run": c.transcription_backfill_per_run,
            "drain_interval_minutes": c.transcription_drain_interval_minutes,
            "ask_rate_limit": c.transcription_ask_rate_limit,
            "ask_max_open": c.transcription_ask_max_open,
            "priority_chat_ids": list(c.transcription_priority_chat_ids),
        },
        "follow_chat_migrations": c.follow_chat_migrations,
        "deduplicate_media": c.deduplicate_media,
        "viewer": {
            "display_chat_ids": sorted(c.display_chat_ids),
            "viewer_timezone": c.viewer_timezone,
            "enable_notifications": c.enable_notifications,
            "push_notifications": c.push_notifications,
            "vapid_private_key": p.secret(c.vapid_private_key),
            "vapid_public_key": p.secret(c.vapid_public_key),
            "vapid_contact": p.secret(c.vapid_contact),
            "stats_calculation_hour": c.stats_calculation_hour,
            "show_stats": c.show_stats,
        },
        "derived": {
            "max_media_size_bytes": c.get_max_media_size_bytes(),
            "parallel_download_min_size_bytes": c.get_parallel_download_min_size_bytes(),
            "parallel_download_part_size_bytes": c.get_parallel_download_part_size_bytes(),
        },
    }


def child(checkout):
    """Load ``Config`` from the process environment and print the projection."""
    import logging
    import types

    request = json.load(sys.stdin)
    counts = {"config": 0, "dotenv": 0}

    class Count(logging.Handler):
        def emit(self, record):
            if record.levelno >= logging.WARNING:
                counts["dotenv" if record.name.startswith("dotenv") else "config"] += 1

    logging.getLogger().addHandler(Count())
    if request["transport"] == "dotenv":
        try:
            import dotenv
        except ImportError:
            print(json.dumps({"outcome": "harness", "reason": "python-dotenv is not installed"}))
            return
        # config.py calls load_dotenv() at import; its discovery starts beside
        # the installed package, the checkout, so load the scratch file here.
        dotenv.load_dotenv(dotenv_path=request["dotenv"], override=False)
    # Never let the import-time load_dotenv() read a .env beside the checkout.
    stub = types.ModuleType("dotenv")
    stub.load_dotenv = lambda *args, **kwargs: False
    sys.modules["dotenv"] = stub
    sys.path.insert(0, checkout)
    from telegram_archive import config as module

    known = set(request["known"])
    projector = Projector(request["root"], request["jail"], request["refs"])
    try:
        projection = python_projection(module.Config(), module, projector)
    except OSError:
        projection = {"outcome": "error", "error": {"kind": "io", "names": []}}
    except ValueError as e:
        projection = {"outcome": "error", "error": {"kind": "invalid", "names": error_names(str(e), known)}}
    except Exception as e:
        projection = {"outcome": "error", "error": {"kind": "python:" + type(e).__name__, "names": []}}
    if projection["outcome"] == "ok":
        projection["warnings"] = counts
    print(json.dumps(projection))


# ---------------------------------------------------------------------------
# Comparison
# ---------------------------------------------------------------------------

HOST_FIELDS = ("media.download_document_mime_extensions",)


def same(a, b):
    if isinstance(a, bool) or isinstance(b, bool):
        return type(a) is type(b) and a == b
    if isinstance(a, (int, float)) and isinstance(b, (int, float)):
        return a == b
    return type(a) is type(b) and a == b


def diff(a, b, path=""):
    if isinstance(a, dict) and isinstance(b, dict):
        out = []
        for key in sorted(set(a) | set(b)):
            sub = f"{path}.{key}" if path else key
            if key not in a or key not in b:
                out.append((sub, a.get(key, "<missing>"), b.get(key, "<missing>")))
            else:
                out.extend(diff(a[key], b[key], sub))
        return out
    if isinstance(a, list) and isinstance(b, list) and len(a) == len(b):
        out = []
        for i, (x, y) in enumerate(zip(a, b, strict=True)):
            out.extend(diff(x, y, f"{path}[{i}]"))
        return out
    return [] if same(a, b) else [(path, a, b)]


def compare(python_run, rust_run):
    """Differences between two runs as (field, python, rust)."""
    a, b = python_run.projection, rust_run.projection
    if a["outcome"] != b["outcome"]:
        out = [("outcome", a["outcome"], b["outcome"])]
        for side in (a, b):
            if side["outcome"] == "error":
                out.append(("error", a.get("error"), b.get("error")))
                break
        return out
    out = diff(a, b)
    if python_run.created != rust_run.created:
        out.append(("created", list(python_run.created), list(rust_run.created)))
    return out


def short(value):
    text = json.dumps(value, sort_keys=True, ensure_ascii=False)
    return text if len(text) <= 160 else text[:157] + "..."


# ---------------------------------------------------------------------------
# Command line
# ---------------------------------------------------------------------------


def default_checkout():
    candidate = HERE.parents[3]
    return candidate if (candidate / "telegram_archive/config.py").is_file() else None


def inventory(universe, extraction, cases):
    combos = []
    for combo in extraction.combos:
        combos.append(
            {
                "name": combo.name,
                "source": combo.source,
                "transports": list(combo.transports),
                "note": combo.note,
                "keys": [
                    {
                        "key": a.key,
                        "line": a.line,
                        "original_sha256_12": None if a.value is None else digest(a.value),
                        "shape": None if a.value is None else synthesize(universe, a.key, a.value).shape,
                        "known": universe.known(a.key),
                    }
                    for a in combo.assignments
                ],
            }
        )
    example_keys = {a.key for c in extraction.combos for a in c.assignments}
    return {
        "universe": {
            "python": sorted(universe.python),
            "rust": sorted(universe.rust),
            "python_only": sorted(universe.python - universe.rust),
            "rust_only": sorted(universe.rust - universe.python),
            "issue": sorted(universe.issue),
            "account_suffixes": sorted(universe.account_suffixes),
        },
        "examples_unknown_to_loaders": sorted(k for k in example_keys if not universe.known(k)),
        "loader_keys_without_example": sorted(k for k in universe.python | universe.rust if k not in example_keys),
        "templated": extraction.templated,
        "skipped": extraction.skipped,
        "combinations": combos,
        "cases": [
            {
                "name": case.name,
                "transport": case.transport,
                "sources": case.sources,
                "shapes": case.shapes,
                "synthetic": {
                    k: ("<secret>" if v.secret and v.text.strip() else v.text) for k, v in sorted(case.env.items())
                },
                "dropped_harness_keys": case.dropped,
                "harness_defaults": case.harness,
            }
            for case in cases
        ],
    }


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--checkout", type=Path, default=default_checkout(), help="Telegram Archive checkout root")
    parser.add_argument("--candidate", type=Path, help="built ta-config example config_probe")
    parser.add_argument(
        "--python", type=Path, default=Path(sys.executable), help="Python 3.14 with the checkout's dependencies"
    )
    parser.add_argument(
        "--issue-keys",
        action="append",
        default=[],
        metavar="FILE",
        help="key names collected from issues, one per line",
    )
    parser.add_argument("--issue-groups", type=Path, help="JSON arrays of configuration names only")
    parser.add_argument("--transport", choices=("environ", "dotenv", "both"), default="both")
    parser.add_argument("--case", action="append", default=[], help="run only this case (repeatable)")
    parser.add_argument("--list", action="store_true", help="print case names and exit")
    parser.add_argument(
        "--inventory", type=Path, nargs="?", const=Path("-"), help="write the inventory JSON (- for stdout) and exit"
    )
    parser.add_argument("--workdir", type=Path, help="scratch parent (default: a new system temp directory)")
    parser.add_argument("--no-sandbox", action="store_true", help="do not wrap probes in sandbox-exec on macOS")
    parser.add_argument("--child", help=argparse.SUPPRESS)
    args = parser.parse_args(argv)
    if args.child:
        child(args.child)
        return 0
    if args.checkout is None:
        parser.error("--checkout is required outside a checkout")
    checkout = args.checkout.resolve()
    universe = load_universe(checkout, read_issue_keys(args.issue_keys))
    extraction = extract(universe, checkout)
    transports = ("environ", "dotenv") if args.transport == "both" else (args.transport,)
    cases = build_cases(universe, extraction, transports)
    if args.issue_groups:
        cases.extend(grouped_cases(universe, issue_groups(args.issue_groups), transports))
    if args.case:
        wanted = set(args.case)
        cases = [c for c in cases if c.name in wanted]
        missing = wanted - {c.name for c in cases}
        if missing:
            parser.error(f"unknown case {sorted(missing)[0]}")
    if args.list:
        for case in cases:
            print(case.name)
        return 0
    if args.inventory:
        text = json.dumps(inventory(universe, extraction, cases), indent=2, ensure_ascii=False) + "\n"
        if str(args.inventory) == "-":
            sys.stdout.write(text)
        else:
            args.inventory.write_text(text, encoding="utf-8")
            print(f"{len(extraction.combos)} combinations, {len(cases)} cases -> {args.inventory}")
        return 0
    if args.candidate is None:
        parser.error("--candidate is required to compare")
    candidate = args.candidate.resolve()
    if "dotenv" in transports and candidate.read_bytes()[:2] == b"#!":
        # A wrapper would start the real probe from its build directory, where
        # ta-config's .env discovery walks the checkout. Copies need a binary.
        parser.error("a script candidate needs --transport environ")
    before = hashlib.sha256(candidate.read_bytes()).hexdigest()
    known = universe.keys | {f"TG_ACCOUNT_{n}_{s}" for n in range(1, 10) for s in universe.account_suffixes}
    parent = Path(tempfile.mkdtemp(prefix="ta-configs-", dir=args.workdir)).resolve()
    mismatches, invalid, skipped, counts = 0, 0, 0, {}
    try:
        for number, case in enumerate(cases):
            jail = parent / f"c{number}"
            reason = case.skip or unsafe_paths(case, jail)
            if reason:
                skipped += 1
                print(f"SKIP {case.name}: {reason}")
                continue
            print(f"CASE {case.name} [{case.transport}] {', '.join(sorted(case.env))}")
            runs_ = [
                invoke(side, case, jail, candidate, args.python, checkout, known, not args.no_sandbox)
                for side in ("python", "rust")
            ]
            shutil.rmtree(jail, ignore_errors=True)
            bad = [r.invalid for r in runs_ if r.invalid]
            if bad:
                invalid += 1
                print(f"INVALID {case.name}: {'; '.join(bad)}")
                continue
            changes = compare(*runs_)
            for path, a, b in changes:
                tag = " [host mime database]" if path in HOST_FIELDS else ""
                print(f"DIFF {case.name} {path}{tag}\n  Python {short(a)}\n  Rust   {short(b)}")
                top = path.split(".")[0].split("[")[0]
                counts[top] = counts.get(top, 0) + 1
            mismatches += bool(changes)
    finally:
        shutil.rmtree(parent, ignore_errors=True)
    if hashlib.sha256(candidate.read_bytes()).hexdigest() != before:
        print("INVALID run: the candidate changed during the run")
        return 2
    print(f"{len(cases)} cases, {mismatches} differ, {invalid} invalid, {skipped} skipped")
    for top, count in sorted(counts.items(), key=lambda item: (-item[1], item[0])):
        print(f"  {count:4} {top}")
    if invalid or skipped or not cases:
        return 2
    return 1 if mismatches else 0


if __name__ == "__main__":
    sys.exit(main())
