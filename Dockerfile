# Self-contained Rust image for Telegram Archive.
#
# The Python image and its viewer base image were removed with the Python
# runtime. The binary is statically self-contained apart from ffmpeg (voice
# transcription) and media-types (MIME lookups); the viewer assets are copied
# from web/.
FROM rust:1.97-bookworm AS builder

# Optional sparse registry mirror for networks where crates.io is unreachable.
# Leave empty for the default crates.io registry.
ARG CARGO_REGISTRY=

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
# `html_export.rs` embeds web/static/export/style.css at compile time.
COPY web ./web
RUN if [ -n "$CARGO_REGISTRY" ]; then \
      mkdir -p "$CARGO_HOME" && \
      printf '[source.crates-io]\nreplace-with = "mirror"\n[source.mirror]\nregistry = "sparse+%s"\n' "$CARGO_REGISTRY" > "$CARGO_HOME/config.toml"; \
    fi \
    && cargo build --release --locked --bin telegram-archive

FROM debian:bookworm-slim

# Optional Debian mirror for networks where deb.debian.org is blocked.
ARG DEBIAN_MIRROR=https://deb.debian.org/debian
ARG DEBIAN_SECURITY_MIRROR=https://deb.debian.org/debian-security

RUN sed -i \
      -e "s#http://deb.debian.org/debian-security#${DEBIAN_SECURITY_MIRROR}#g" \
      -e "s#http://deb.debian.org/debian#${DEBIAN_MIRROR}#g" \
      /etc/apt/sources.list.d/debian.sources \
    && apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates \
      ffmpeg \
      media-types \
    && rm -rf /var/lib/apt/lists/*

RUN useradd -m -u 1000 -s /usr/sbin/nologin telegram \
    && mkdir -p /data/backups /app \
    && chown -R telegram:telegram /data /app

COPY --from=builder /src/target/release/telegram-archive /usr/local/bin/telegram-archive
COPY --chown=telegram:telegram web /app/web

ENV BACKUP_PATH=/data/backups \
    TA_ASSETS_DIR=/app/web \
    LOG_LEVEL=INFO

VOLUME ["/data"]
EXPOSE 8000
USER telegram

ENTRYPOINT ["telegram-archive"]
CMD ["schedule"]
