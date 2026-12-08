# Multi-stage build for AIMP node
FROM rust:1.85-bookworm AS builder

WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY aimp_node/ aimp_node/
# Workspace member: cargo refuses to load the workspace when a member manifest is
# missing, even though only aimp_node is built. Source only (~100K), never compiled.
COPY benchmarks/ benchmarks/

RUN cargo build --release --manifest-path aimp_node/Cargo.toml

# Runtime image
FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates iproute2 && \
    rm -rf /var/lib/apt/lists/* && \
    useradd --system --uid 10001 --create-home --home-dir /var/lib/aimp --shell /usr/sbin/nologin aimp && \
    mkdir -p /var/lib/aimp/aimp_state && \
    chown -R aimp:aimp /var/lib/aimp

COPY --from=builder /build/target/release/aimp_node /usr/local/bin/aimp_node

WORKDIR /var/lib/aimp
USER aimp

EXPOSE 1337/udp 9090/tcp

ENTRYPOINT ["aimp_node"]
CMD ["--headless", "--port", "1337"]
