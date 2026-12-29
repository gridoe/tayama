# Build on the machine that will run it: on a Pi this builds for arm64.
FROM rust:1-bookworm AS build
# libopus is compiled in, with CMake.
RUN apt-get update \
    && apt-get install -y --no-install-recommends cmake \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY assets assets
COPY docs/COMMANDS.md docs/COMMANDS.md
RUN cargo build --release --locked --bin tayama

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --home-dir /data tayama \
    && mkdir /data \
    && chown tayama /data
COPY --from=build /app/target/release/tayama /usr/local/bin/tayama
ENV TAYAMA_DATA_DIR=/data \
    RUST_LOG=info \
    MALLOC_ARENA_MAX=2
USER tayama
VOLUME /data
ENTRYPOINT ["/usr/local/bin/tayama"]
