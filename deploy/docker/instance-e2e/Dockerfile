# The agent runtime's container e2e (Ever One spec 016 decision 33, A5-11): the pinned runtimes
# (versions.lock.toml), offline from any model — the fakes answer every call. Used for the local run
# and by .github/workflows/instance-agent-e2e.yml. Not a product image.
FROM rust:1.101.0-bookworm

ARG NODE_VERSION=26.12.1
ARG CLAUDE_CODE_VERSION=2.1.302
ARG CODEX_VERSION=0.163.0

RUN apt-get update \
 && apt-get install -y --no-install-recommends tmux git ca-certificates xz-utils \
 && rm -rf /var/lib/apt/lists/*

RUN curl -fsSL "https://nodejs.org/dist/v${NODE_VERSION}/node-v${NODE_VERSION}-linux-x64.tar.xz" -o /tmp/node.tar.xz \
 && tar -xJf /tmp/node.tar.xz -C /usr/local --strip-components=1 \
 && rm /tmp/node.tar.xz

RUN npm install -g --no-audit --no-fund "@anthropic-ai/claude-code@${CLAUDE_CODE_VERSION}" "@openai/codex@${CODEX_VERSION}"

COPY deploy/docker/agent-base/files/ever-cc-bridge /opt/ever-cc-bridge
RUN cd /opt/ever-cc-bridge && npm install --omit=dev --no-audit --no-fund

# A non-root runner (the harness never runs as root on a machine either); cargo's caches are its.
RUN useradd -m -u 1000 tester \
 && git config --system user.email e2e@ever-zero.invalid \
 && git config --system user.name "Ever e2e" \
 && mkdir -p /target /home/tester/.cargo \
 && chown -R tester /target /home/tester/.cargo
ENV CARGO_HOME=/home/tester/.cargo \
    CARGO_TARGET_DIR=/target \
    PATH=/usr/local/cargo/bin:/usr/local/bin:/usr/bin:/bin \
    CARGO_INCREMENTAL=0 \
    CARGO_PROFILE_DEV_DEBUG=0 \
    CARGO_PROFILE_TEST_DEBUG=0 \
    EVER_E2E_CLAUDE=/usr/local/bin/claude \
    EVER_E2E_CODEX=/usr/local/bin/codex \
    EVER_E2E_NODE=/usr/local/bin/node \
    EVER_E2E_BRIDGE=/opt/ever-cc-bridge/bridge.mjs
USER tester
WORKDIR /src
