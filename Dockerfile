FROM rust:1-bookworm AS build
WORKDIR /src
# Cache dependencies separately from the source.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && cargo build --release && rm -rf src
COPY src ./src
RUN touch src/main.rs && cargo build --release

FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends openssh-client ca-certificates curl \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/switchyard /usr/local/bin/switchyard
ENV CONFIG_PATH=/config/config.toml RUST_LOG=info
# /data is the container's own writable layer on purpose (no VOLUME): an
# anonymous volume would linger on the host after the container is recreated.
EXPOSE 11434 8090 8091
# Set HEALTH_URL if you change `listen` in config.toml.
HEALTHCHECK --interval=30s --timeout=3s CMD curl -sf "${HEALTH_URL:-http://127.0.0.1:11434/}" || exit 1
ENTRYPOINT ["/usr/local/bin/switchyard"]
