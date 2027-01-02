# syntax=docker/dockerfile:1
# =============================================================================
#  Ever One — ONE image: the `ever-one` binary plus the built web app.
#
#    docker build -f deploy/docker/one/Dockerfile -t ever-one .
#    docker run -e DATABASE_URL=... -p 8080:8080 ever-one serve --with-worker
#
#  `serve` and `worker` are commands of the same binary, so the deployment chooses the role.
#  Build from the repository ROOT: the context is the workspace.
# =============================================================================

# ── web: the SolidJS app ─────────────────────────────────────────────────────
FROM node:26.12.1-bookworm-slim AS web
ARG VERDACCIO_REGISTRY=""
WORKDIR /src
# Node 25+ no longer ships corepack (on node:26 a bare `corepack enable` exits 127), so install it
# from npm first.
RUN npm install -g corepack@0.36.0 && corepack enable
COPY package.json pnpm-lock.yaml pnpm-workspace.yaml tsconfig.base.json ./
COPY packages packages
COPY apps/app apps/app
# The docs site is a separate image: only its manifest comes along, so the workspace matches the
# lockfile exactly and the install is frozen (an empty stand-in would make pnpm re-resolve).
COPY apps/docs/package.json apps/docs/package.json
RUN if [ -n "$VERDACCIO_REGISTRY" ]; then pnpm config set registry "$VERDACCIO_REGISTRY"; fi \
    && pnpm install --frozen-lockfile --filter "@ever-one/app..." \
    && pnpm --filter @ever-one/app build

# ── rust: the binary ─────────────────────────────────────────────────────────
FROM lukemathwalker/cargo-chef:0.1.79-rust-1.101.0-bookworm AS chef
WORKDIR /app
ENV RUSTUP_TOOLCHAIN=$RUST_VERSION

FROM chef AS planner
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates crates
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --release --locked --recipe-path recipe.json -p ever-one-server
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates crates
RUN cargo build --release --locked -p ever-one-server && ls -l target/release/ever-one

# ── runner: what console sessions and jobs run in ───────────────────────────
# `ever-one runner` (the agent), git, and the `0` CLI (@ever-zero/cli, from a restricted npm
# package, so it installs only when the build gets an npm token as the `npmrc` secret; without one the
# image still runs any other command a job names).
#   docker build -f deploy/docker/one/Dockerfile --target runner --secret id=npmrc,src=$HOME/.npmrc .
# Pinned to 0.1.15, the newest release that installs: 0.1.16–0.1.18 list `@ever-zero/compliance-sec`
# (not published) as a dependency, so npm answers 404 for it. Move to
# `latest` once zero ships a release that drops that dependency.
FROM node:26-bookworm-slim AS runner
ARG EVER_CLI_VERSION=0.1.15
RUN apt-get update     && apt-get install -y --no-install-recommends ca-certificates git     && rm -rf /var/lib/apt/lists/*     && groupadd --system --gid 10001 one     && useradd --system --uid 10001 --gid one --create-home --home-dir /home/one --shell /bin/bash one
RUN --mount=type=secret,id=npmrc,target=/root/.npmrc     if [ -s /root/.npmrc ]; then npm install -g --fetch-retries=6 --fetch-retry-mintimeout=20000 --fetch-retry-maxtimeout=180000 --fetch-timeout=600000 "@ever-zero/cli@${EVER_CLI_VERSION}" || echo "WARNING: npm could not install @ever-zero/cli@${EVER_CLI_VERSION} (a 404 means the token lacks read access or a dependency is unpublished): building the runner without the 0 CLI";     else echo "no npm token: building the runner without the 0 CLI"; fi
COPY --from=builder /app/target/release/ever-one /usr/local/bin/ever-one
# `ever-one connect` keeps its server token here; it runs as root (`--user 0`) and starts jobs as
# `one`, so job code cannot read the token.
RUN mkdir -p /var/lib/ever-one && chmod 0700 /var/lib/ever-one
USER one
WORKDIR /home/one
ENV TERM=xterm-256color
ENTRYPOINT ["ever-one"]
CMD ["runner"]

# ── static: `ever-one static`, the file server of `static` builds (spec 032 decision 11) ──
# A `static` build copies its files into /srv of this image (`ever-one-static`).
FROM debian:bookworm-slim AS static
RUN groupadd --system --gid 10001 one \
    && useradd --system --uid 10001 --gid one --home-dir /srv --shell /usr/sbin/nologin one \
    && mkdir -p /srv
COPY --from=builder /app/target/release/ever-one /usr/local/bin/ever-one
ENV EVER_STATIC_DIR=/srv \
    PORT=8080
EXPOSE 8080
USER one
STOPSIGNAL SIGINT
ENTRYPOINT ["ever-one"]
CMD ["static"]

# ── build-step: `ever-one build-step`, a build's client on a server (spec 032 decision 5) ──
# The node's agent runs this image (`ever-one-builder`) once per build beside the node's BuildKit:
# it checks out the source, writes the Dockerfile when the detector does, and drives `buildctl`
# over BuildKit's socket. It never sees the container engine's socket. `buildctl` comes from the
# BuildKit release the agent runs (the same pin as `builder-node`'s).
FROM moby/buildkit:v0.27.1@sha256:1e110c71d389d6d24f67b9438e2f7b8da749a6ff407b22a1631e025c95599368 AS buildkit

FROM debian:bookworm-slim AS build-step
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates git git-lfs openssh-client \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 one \
    && useradd --system --uid 10001 --gid one --create-home --home-dir /home/one --shell /usr/sbin/nologin one
COPY --from=buildkit /usr/bin/buildctl /usr/local/bin/buildctl
COPY --from=builder /app/target/release/ever-one /usr/local/bin/ever-one
# The agent runs it as 10001:10001 (`one`) with every capability dropped.
USER one
WORKDIR /home/one
ENTRYPOINT ["ever-one"]
CMD ["build-step"]

# ── runtime ──────────────────────────────────────────────────────────────────
# bookworm-slim (not distroless) so operators have a shell for `ever-one migrate` and friends.
FROM debian:bookworm-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 one \
    && useradd --system --uid 10001 --gid one --home-dir /app --shell /usr/sbin/nologin one
WORKDIR /app
COPY --from=builder /app/target/release/ever-one /usr/local/bin/ever-one
COPY --from=web /src/apps/app/dist /app/web
ENV ONE_BIND=0.0.0.0:8080 \
    ONE_WEB_DIR=/app/web \
    ONE_LOG_FORMAT=json
# The commit the image is built from: each replica records it in `one_replica` (spec 056 decision
# 27), so two images of one version are told apart in a rolling upgrade (decision 28a).
ARG EVER_ONE_COMMIT=""
ENV ONE_BUILD_COMMIT=$EVER_ONE_COMMIT
EXPOSE 8080
USER one
# The binary shuts down on SIGINT and SIGTERM; SIGINT is the one tokio::signal::ctrl_c handles on
# every platform, so it is what the container runtime sends.
STOPSIGNAL SIGINT
ENTRYPOINT ["ever-one"]
CMD ["serve"]
