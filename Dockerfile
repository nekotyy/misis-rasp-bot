FROM rust:1-slim AS builder

WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY schema.sql ./
COPY src ./src

RUN cargo build --release --locked

FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        tzdata \
    && rm -rf /var/lib/apt/lists/*

RUN groupadd -g 10001 appgroup && \
    useradd -u 10001 -g appgroup -d /app -s /usr/sbin/nologin appuser

WORKDIR /app
COPY --from=builder /app/target/release/misis-rasp-core /usr/local/bin/misis-rasp-bot
COPY --chmod=755 docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh
RUN mkdir -p /app/runtime && chown -R appuser:appgroup /app

USER appuser

ENV DATABASE_PATH=/app/runtime/bot.db \
    LESSON_COUNTERS_PATH=/app/runtime/lesson_counters.json \
    TZ=Europe/Moscow \
    PORT=8000
EXPOSE 8000

ENTRYPOINT ["/usr/local/bin/docker-entrypoint.sh"]
CMD ["/usr/local/bin/misis-rasp-bot"]
