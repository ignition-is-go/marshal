FROM rust:1-bookworm AS builder

WORKDIR /usr/src/marshal

RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config \
    libssl-dev \
    && rm -rf /var/lib/apt/lists/*

COPY . .

RUN cargo build --release --locked -p marshal-daemon

FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    libssl3 \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd -g 10001 marshal \
    && useradd -u 10001 -g 10001 -d /var/lib/marshal -s /usr/sbin/nologin -M marshal \
    && mkdir -p /var/lib/marshal \
    && chown -R 10001:10001 /var/lib/marshal

COPY --from=builder /usr/src/marshal/target/release/marshal-daemon /usr/local/bin/marshal-daemon

USER 10001:10001
WORKDIR /var/lib/marshal

ENV MARSHAL_BIND=0.0.0.0:6155 \
    MARSHAL_HOOK_BIND=0.0.0.0:6156 \
    MARSHAL_STATE_DIR=/var/lib/marshal

EXPOSE 6155 6156 6162

ENTRYPOINT ["/usr/local/bin/marshal-daemon"]
