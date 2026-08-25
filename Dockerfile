FROM rust:1-bookworm AS builder

WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY src ./src

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git/db \
    --mount=type=cache,target=/app/target \
    cargo build --release --locked \
    && cp /app/target/release/chapter_updater /chapter_updater

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --create-home --home-dir /app --shell /usr/sbin/nologin appuser \
    && mkdir -p /app/data \
    && chown -R appuser:appuser /app

WORKDIR /app

COPY --from=builder /chapter_updater /usr/local/bin/chapter_updater

ENV POLL_INTERVAL_SECS=60
ENV STATE_FILE=/app/data/chapter_state.txt
ENV HEALTH_ADDR=0.0.0.0:8080
ENV HEALTH_STALE_AFTER_SECS=900

EXPOSE 8080

VOLUME ["/app/data"]

USER appuser

ENTRYPOINT ["chapter_updater"]
