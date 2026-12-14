# syntax=docker/dockerfile:1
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
    && mkdir -p /data/backups \
    && chown -R telegram:telegram /data
ENV TA_CONTAINER=1 BACKUP_PATH=/data/backups LOG_LEVEL=INFO

FROM runtime AS viewer
RUN apt-get update && apt-get install -y --no-install-recommends curl jq \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /app/src/web \
    && ln -s /app/telegram_archive/web/static /app/src/web/static
COPY telegram_archive/web/templates/ telegram_archive/web/templates/
COPY telegram_archive/web/static/ telegram_archive/web/static/
COPY --from=builder /build/rust/target/release/telegram-archive /usr/local/bin/

COPY --chmod=755 rust/docker/start-viewer.sh /usr/local/bin/start-viewer
COPY --chmod=755 <<'EOF' /usr/local/bin/check-viewer
#!/bin/sh
set -eu
url=${HEALTHCHECK_URL:-http://127.0.0.1:${VIEWER_PORT:-8000}/api/health}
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
HEALTHCHECK --interval=30s --timeout=10s --start-period=30s --retries=3 \
    CMD ["/usr/local/bin/check-viewer"]
# The viewer drains requests on Ctrl+C.
STOPSIGNAL SIGINT
ENTRYPOINT ["/usr/local/bin/start-viewer"]
CMD ["telegram-archive", "viewer"]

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
    done

USER telegram
VOLUME ["/data"]
HEALTHCHECK --interval=60s --timeout=10s --start-period=300s --retries=3 \
    CMD ["telegram-archive", "check-health"]
ENTRYPOINT ["/usr/local/bin/start-archive"]
CMD ["telegram-archive", "schedule"]
