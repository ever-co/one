# syntax=docker/dockerfile:1.10
# ever-agent-base, OCI format: the image of gVisor `sandbox` pods (spec 020 decisions 1–2; provisioning
# spec §4.1, §3.8; instance-agent spec §11.7). The same scripts as every VM format, with
# EVER_IMAGE_PROFILE=sandbox: one uid (`ever-agent`, 990), no init system, nothing setuid, the runtimes
# that need no rootless Docker. Build from deploy/docker/agent-base:
#
#   docker buildx build -f oci/Dockerfile --build-arg IMAGE_VERSION=2026.11 \
#     --build-arg ALLOW_PENDING_RUNTIME=true -t ghcr.io/ever-co/agent-base:2026.11 .
#
# A development build may carry a runtime binary built from this checkout (never selectable, labelled
# runtime=local): add `--build-context runtime=<dir holding ever-instance-agent>`.

ARG BASE=docker.io/library/ubuntu:26.04@sha256:c098726dd9b9733f3e885f8de0ef375206a311b0a317eadc40d347b1115fb944

# Empty unless the build names a `runtime` context (the local development binary).
FROM scratch AS runtime

FROM ${BASE} AS image
ARG IMAGE_VERSION
ARG ALLOW_PENDING_RUNTIME=false
SHELL ["/bin/bash", "-euo", "pipefail", "-c"]
ENV STAGE_DIR=/tmp/agent-base \
    EVER_IMAGE_PROFILE=sandbox \
    AGENT_IMAGE_FORMAT=oci \
    DEBIAN_FRONTEND=noninteractive \
    LANG=C.UTF-8

# The scripts read the lock with python3 before 00-base installs the rest.
RUN apt-get update -q && apt-get install -y -q --no-install-recommends python3 ca-certificates && rm -rf /var/lib/apt/lists/*

COPY versions.lock.toml ${STAGE_DIR}/versions.lock.toml
COPY scripts ${STAGE_DIR}/scripts
COPY files ${STAGE_DIR}/files
COPY tests ${STAGE_DIR}/tests
COPY acceptance.sh ${STAGE_DIR}/acceptance.sh

RUN [[ -n "${IMAGE_VERSION:-}" ]] || { echo "IMAGE_VERSION is required" >&2; exit 1; }; \
    export IMAGE_VERSION ALLOW_PENDING_RUNTIME; \
    for s in 00-base 10-packages 20-docker-rootless; do bash "${STAGE_DIR}/scripts/${s}.sh"; done
RUN export IMAGE_VERSION ALLOW_PENDING_RUNTIME; \
    for s in 30-node 40-rust; do bash "${STAGE_DIR}/scripts/${s}.sh"; done
RUN export IMAGE_VERSION ALLOW_PENDING_RUNTIME; bash "${STAGE_DIR}/scripts/50-runtimes.sh"
RUN --mount=type=bind,from=runtime,target=/tmp/runtime-local \
    export IMAGE_VERSION ALLOW_PENDING_RUNTIME; \
    if [[ -x /tmp/runtime-local/ever-instance-agent ]]; then export EVER_RUNTIME_LOCAL=/tmp/runtime-local/ever-instance-agent; fi; \
    for s in 60-ever-binaries 70-observability 80-hardening 90-cleanup; do bash "${STAGE_DIR}/scripts/${s}.sh"; done

# The pod (provisioning spec §3.8): the PVC at /srv, tmpfs at /run/ever-instance-agent and /tmp, the
# root filesystem read-only, one uid. The supervisor runs in pod mode (`run --init`).
ENV HOME=/srv/state/home-agent \
    RUSTUP_HOME=/opt/ever/rust/rustup \
    PATH=/opt/ever/node/bin:/opt/ever/npm-global/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
USER 990:990
WORKDIR /srv
VOLUME ["/srv", "/run/ever-instance-agent", "/tmp"]
LABEL org.opencontainers.image.source="https://github.com/ever-co/one" \
      org.opencontainers.image.licenses="Apache-2.0" \
      one.ever.co/image-family="ever-agent-base" \
      one.ever.co/image-version="${IMAGE_VERSION}" \
      one.ever.co/profile="sandbox" \
      one.ever.co/channel="canary"
ENTRYPOINT ["/usr/local/bin/ever-instance-agent"]
CMD ["run", "--init"]
