# syntax=docker/dockerfile:1
# social-bot: operator UI + schedulers in one container.
# Build from the repository root:
#   docker compose build      &&  docker compose up -d
# Build on the same Debian release as the runtime (bookworm), so the binaries
# link against the runtime's glibc rather than a newer one.
FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY apps ./apps
COPY crates ./crates
COPY xtask ./xtask
RUN cargo build --release --locked -p social-bot-cli -p social-bot-api

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=build /src/target/release/social-bot /usr/local/bin/social-bot
COPY --from=build /src/target/release/social-bot-serve /usr/local/bin/social-bot-serve
COPY config.yaml /app/config.yaml

# Non-root runtime user. uid/gid 1000 matches the host's ./data owner, so the
# bind-mounted queue/state/media stay writable and are not created root-owned.
ARG UID=1000
ARG GID=1000
RUN groupadd --gid "$GID" socialbot \
    && useradd --uid "$UID" --gid "$GID" --no-create-home --shell /usr/sbin/nologin socialbot \
    && mkdir -p /app/data \
    && chown -R "$UID:$GID" /app
USER socialbot

ENV SOCIAL_BOT_HOME=/app SOCIAL_BOT_BIND=0.0.0.0:8080
EXPOSE 8080
CMD ["social-bot-serve"]
