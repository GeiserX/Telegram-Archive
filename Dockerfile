# syntax=docker/dockerfile:1
# Build with --target python-rollback for the previous Python runtime.
# Builder stage: the C toolchain lives here and only here. Every compiled
# dependency in uv.lock ships a cp315 manylinux wheel today, but keeping gcc
# in the builder means a future sdist-only dependency still builds — without
# publishing a 182 MB compiler layer the runtime never invokes.
FROM python:3.15-slim AS python-builder

WORKDIR /app

RUN apt-get update && apt-get install -y --no-install-recommends \
    gcc \
    && rm -rf /var/lib/apt/lists/*

# Install uv for fast, reproducible dependency installation
COPY --from=ghcr.io/astral-sh/uv:0.11 /uv /bin/uv

# Install dependencies (locked versions)
# --locked fails the build if uv.lock is out of date with pyproject.toml,
# instead of silently shipping an image that is missing a declared dependency.
COPY pyproject.toml uv.lock ./
RUN uv sync --locked --no-dev --no-install-project

# Runtime stage: ffmpeg (video thumbnail extraction) is the only system
# dependency the runtime actually invokes.
FROM python:3.15-slim AS python-rollback

WORKDIR /app

# media-types ships /etc/mime.types, which python's mimetypes module reads.
# Without it the slim image falls back to python's small built-in table and
# DOWNLOAD_DOCUMENT_MIME_TYPES silently loses its filename-extension fallback
# for types that table does not carry (application/rtf among them).
# The ca-certificates upgrade: the base image's 20250419 still trusts the
# compromised eMudhra intermediates; trixie-security distrusts them.
RUN apt-get update && apt-get install -y --no-install-recommends \
    ffmpeg \
    media-types \
    && apt-get install -y --only-upgrade ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# The venv moves between stages verbatim: both are the same base image, so
# the interpreter path the venv links against is identical.
COPY --from=python-builder /app/.venv /app/.venv

# Copy application code
COPY telegram_archive/ ./telegram_archive/
# telegram_archive/web/{templates,static} are links to these.
COPY web/ ./web/
# The old package name, so compose files that run "python -m src ..." keep working.
COPY src/ ./src/
COPY scripts/ ./scripts/

# Create non-root user for security
RUN useradd -m -u 1000 telegram && \
    mkdir -p /data/backups && \
    chown -R telegram:telegram /data && \
    chmod +x /app/scripts/entrypoint.sh

# Switch to non-root user
USER telegram

# Set default environment variables. ALEMBIC_CONFIG keeps a bare "alembic ..."
# inside the container working now that alembic.ini lives in the package.
ENV BACKUP_PATH=/data/backups \
    LOG_LEVEL=INFO \
    PYTHONPATH=/app \
    PYTHONDONTWRITEBYTECODE=1 \
    PYTHONUNBUFFERED=1 \
    ALEMBIC_CONFIG=/app/telegram_archive/alembic.ini \
    PATH="/app/.venv/bin:$PATH"

# Volume for persistent data
VOLUME ["/data"]

# A dead archiver must not look healthy: the scheduler touches a heartbeat
# file while its event loop is responsive; this check compares its age.
# start-period covers entrypoint migrations + Telegram connect on big archives.
HEALTHCHECK --interval=60s --timeout=10s --start-period=300s --retries=3 \
  CMD ["python3", "/app/scripts/healthcheck_backup.py"]

# Entrypoint runs migrations, then hands off to CMD
ENTRYPOINT ["/app/scripts/entrypoint.sh"]

# Default: run the scheduler. A deployment that starts this image with no
# command of its own (Unraid's Community Applications, `docker run <image>`,
# a bare Kubernetes pod spec) means "archive my chats", and printing the CLI
# help made such a container exit immediately for no visible reason (#584).
# Help is still one flag away: `python -m telegram_archive --help`.
CMD ["python", "-m", "telegram_archive", "schedule"]

# Build with --target python-viewer-rollback for the previous Python runtime.
FROM python:3.15-slim AS python-viewer-rollback

# Set working directory
WORKDIR /app

# Install system libraries for Pillow + ffmpeg for video thumbnail extraction,
# and upgrade ca-certificates: the base image's 20250419 still trusts the
# compromised eMudhra intermediates; trixie-security distrusts them.
RUN apt-get update && apt-get install -y --no-install-recommends \
    libjpeg62-turbo libwebp7 libwebpmux3 zlib1g \
    ffmpeg \
    && apt-get install -y --only-upgrade ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# Install uv for fast, reproducible dependency installation
COPY --from=ghcr.io/astral-sh/uv:0.11 /uv /bin/uv

# Install dependencies (locked versions)
# --locked fails the build if uv.lock is out of date with pyproject.toml,
# instead of silently shipping an image that is missing a declared dependency.
COPY pyproject.toml uv.lock ./
# Only the viewer's runtime group: the exposed image must not carry the
# capture stack (telethon, cryptg, psycopg2-binary, APScheduler) it can
# never import.
RUN uv sync --locked --no-install-project --only-group viewer-runtime

# Copy only the necessary application code for the viewer
COPY telegram_archive/__init__.py ./telegram_archive/
COPY telegram_archive/config.py ./telegram_archive/
COPY telegram_archive/realtime.py ./telegram_archive/
COPY telegram_archive/status.py ./telegram_archive/
COPY telegram_archive/message_utils.py ./telegram_archive/
COPY telegram_archive/transcription_contract.py ./telegram_archive/
COPY telegram_archive/db/ ./telegram_archive/db/
COPY telegram_archive/web/ ./telegram_archive/web/
# telegram_archive/web/{templates,static} are links to these.
COPY web/ ./web/
# The old package name, so a compose file that runs "uvicorn src.web.main:app" keeps working.
COPY src/ ./src/
# Wallpapers used to be mounted at /app/src/web/static/<file>. Keep that path
# pointing at the static directory the viewer serves.
RUN mkdir -p /app/src/web && ln -s /app/telegram_archive/web/static /app/src/web/static
COPY scripts/healthcheck_viewer.py ./scripts/healthcheck_viewer.py

# Create non-root user for security
RUN useradd -m -u 1000 telegram && \
    mkdir -p /data/backups && \
    chown -R telegram:telegram /app /data

# Switch to non-root user
USER telegram

# Set default environment variables
ENV BACKUP_PATH=/data/backups \
    LOG_LEVEL=INFO \
    PYTHONPATH=/app \
    PATH="/app/.venv/bin:$PATH"

# Volume for persistent data (read-only access to backups)
VOLUME ["/data"]

# Healthy means /api/health answers "ok" — "degraded" (database unreachable)
# is unhealthy, because a viewer that cannot read the archive is not serving.
HEALTHCHECK --interval=30s --timeout=10s --start-period=30s --retries=3 \
  CMD ["python3", "/app/scripts/healthcheck_viewer.py"]

# Expose web viewer port
EXPOSE 8000

# Run web viewer
CMD ["uvicorn", "telegram_archive.web.main:app", "--host", "0.0.0.0", "--port", "8000"]

# One build, two images, one binary. Build from the repository root:
#   --target backup  for drumsergio/telegram-archive (also the default)
#   --target viewer  for drumsergio/telegram-archive-viewer
# Both copy the same telegram-archive executable from the builder stage. The
# viewer image never gets a session folder, generate-dummy-db or Python.
# python, python3, uvicorn and alembic link to each image's wrapper, so 9.x
# docker compose exec and health check commands keep working without Python.
FROM rust:1-trixie AS builder
WORKDIR /build/rust
RUN apt-get update && apt-get install -y --no-install-recommends cmake \
    && rm -rf /var/lib/apt/lists/*
COPY pyproject.toml /build/
COPY rust/Cargo.toml rust/Cargo.lock ./
COPY rust/crates/ crates/
RUN cargo build --locked --release --bin telegram-archive --bin generate-dummy-db

# Root owns /app and everything in it. Only /data and the home of UID 1000 are
# writable by the runtime user.
FROM debian:trixie-slim AS runtime
WORKDIR /app
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates ffmpeg media-types tzdata \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --uid 1000 telegram \
    && ln -s telegram-archive /usr/local/bin/archive-tg \
    && mkdir -p /data/backups \
    && chown -R telegram:telegram /data
ENV TA_CONTAINER=1 BACKUP_PATH=/data/backups LOG_LEVEL=INFO

FROM runtime AS viewer
RUN apt-get update && apt-get install -y --no-install-recommends curl jq \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /app/src/web \
    && ln -s /app/telegram_archive/web/static /app/src/web/static
# Keep root ownership and allow UID 1000 to read assets from a private checkout.
COPY --chmod=u=rwX,go=rX web/templates/ telegram_archive/web/templates/
COPY --chmod=u=rwX,go=rX web/static/ telegram_archive/web/static/
COPY --from=builder --chmod=755 /build/rust/target/release/telegram-archive /usr/local/bin/

COPY --chmod=755 rust/docker/start-viewer.sh /usr/local/bin/start-viewer
COPY --chmod=755 <<'EOF' /usr/local/bin/check-viewer
#!/bin/sh
set -eu
# As the viewer reads it: blanks do not count, and nothing means 8000.
port=$(printf %s "${VIEWER_PORT:-}" | tr -d '[:space:]')
url=${HEALTHCHECK_URL:-http://127.0.0.1:${port:-8000}/api/health}
response=$(curl -sS --max-time 5 --write-out '\n%{http_code}' "$url") || exit 1
printf '%s\n' "$response" | jq -es 'length == 2 and .[0].status == "ok" and .[1] == 200' >/dev/null || exit 1
EOF
RUN for name in python python3 uvicorn alembic; do \
        ln -s start-viewer "/usr/local/bin/$name"; \
    done

ENV VIEWER_WEB_DIR=/app/telegram_archive/web VIEWER_HOST=0.0.0.0 VIEWER_PORT=8000
USER telegram
VOLUME ["/data"]
EXPOSE 8000
# Allow time for the viewer to wait for the backup's first database migration.
HEALTHCHECK --interval=30s --timeout=10s --start-period=600s --retries=3 \
    CMD ["/usr/local/bin/check-viewer"]
# The viewer drains requests on Ctrl+C.
STOPSIGNAL SIGINT
ENTRYPOINT ["/usr/local/bin/start-viewer"]
CMD ["archive-tg", "viewer"]

# Last stage, so a build without --target produces the backup image.
FROM runtime AS backup
RUN mkdir -p /data/session && chown telegram:telegram /data/session
COPY --from=builder /build/rust/target/release/telegram-archive /usr/local/bin/
COPY --from=builder /build/rust/target/release/generate-dummy-db /usr/local/bin/

COPY --chmod=755 rust/docker/start-archive.sh /usr/local/bin/start-archive
COPY --chmod=755 <<'EOF' /usr/local/bin/check-heartbeat
#!/bin/sh
exec telegram-archive check-health "$@"
EOF
RUN for name in python python3 uvicorn alembic; do \
        ln -s start-archive "/usr/local/bin/$name"; \
    done && mkdir -p /usr/local/libexec && \
    for module in listener config; do \
        ln -s ../bin/telegram-archive "/usr/local/libexec/telegram_archive.$module"; \
    done

USER telegram
VOLUME ["/data"]
HEALTHCHECK --interval=60s --timeout=10s --start-period=300s --retries=3 \
    CMD ["archive-tg", "check-health"]
ENTRYPOINT ["/usr/local/bin/start-archive"]
CMD ["archive-tg", "schedule"]
