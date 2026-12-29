# syntax=docker/dockerfile:1
# Build from the repository root. One image provides the server, isolation Job
# and loopback TLS bridge. Only the server container mounts the gateway Secret.
FROM caddy:2.11.9@sha256:ba5419d52b77fc3e52d78418342ed27f009d9d36dbae790d12a5dfbbde1b4ab7 AS bridge

# Match the workspace toolchain.
FROM rust:1.98-trixie@sha256:a8a5f0a1e5fe7dfe1d352591e4a1c7dd2c08fd70475cae872cf3458ba0df0546 AS builder
ENV RUSTUP_TOOLCHAIN=$RUST_VERSION
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates crates
RUN cargo build --release --locked -p ever-one-app-gateway-server --bin ever-app-gateway \
    && install -Dm755 target/release/ever-app-gateway /out/ever-app-gateway
# A fresh inode drops the stock binary's low-port file capability. The only
# bridge listener binds to loopback above 1024, with all capabilities dropped.
COPY --from=bridge /usr/bin/caddy /tmp/caddy
RUN install -m755 /tmp/caddy /out/caddy

FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979
COPY --from=builder /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=builder /out/ /usr/local/bin/
USER 10001:10001
RUN ever-app-gateway --version && caddy version
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/local/bin/ever-app-gateway"]
CMD ["serve"]
