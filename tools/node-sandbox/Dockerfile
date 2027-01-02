# syntax=docker/dockerfile:1
# =============================================================================
#  node-sandbox — a disposable Linux node running the node agent against a real engine
#  (spec 025 / H04; the hosting program's shared test infrastructure).
#
#    bash tools/node-sandbox/build.sh                 # → ever-one/node-sandbox:local
#    docker run --rm -e ONE_AGENT_URL=… -e ONE_AGENT_TOKEN=… \
#      -v /var/run/docker.sock:/var/run/docker.sock ever-one/node-sandbox:local
#
#  The agent is `ever-node` (crates/node), the same `connect` code as `ever-one connect`. The
#  engine is the Docker host's own, through its socket (decision 1's container packaging).
#  Build from the repository ROOT: the context is the workspace.
# =============================================================================

FROM rust:1.101.0-bookworm AS builder
WORKDIR /src
# rust-toolchain.toml is left out: the image's own toolchain builds the agent (the same version),
# without fetching the components the file names for development.
COPY Cargo.toml Cargo.lock ./
COPY crates crates
# Cache mounts keep the registry and the build between image builds (BuildKit).
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --locked --release -p ever-one-node \
    && install -m 0755 target/release/ever-node /ever-node

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates git \
       cryptsetup-bin e2fsprogs mount util-linux \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 one \
    && useradd --system --uid 10001 --gid one --create-home --home-dir /home/one --shell /bin/bash one \
    && mkdir -p /var/lib/ever-one && chmod 0700 /var/lib/ever-one
COPY --from=builder /ever-node /usr/local/bin/ever-node
# The agent runs as root (the engine socket and its token directory need it); runner jobs it
# starts run as `one`.
ENV ONE_AGENT_STATE=/var/lib/ever-one \
    ONE_AGENT_ENGINE_SOCKET=/var/run/docker.sock
STOPSIGNAL SIGINT
ENTRYPOINT ["ever-node"]
CMD ["connect"]
