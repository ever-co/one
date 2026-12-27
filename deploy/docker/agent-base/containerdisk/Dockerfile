# ever-agent-base, KubeVirt containerDisk (spec 020 decision 3; provisioning spec §4.1, §3.8 `vm` mode):
# the signed qcow2 of the `vm` profile in KubeVirt's layout (`/disk/`, owned by the qemu uid 107).
# Build from the directory holding the qcow2 the `qemu` source produced:
#
#   docker buildx build -f containerdisk/Dockerfile --build-arg IMAGE_VERSION=2026.11 \
#     -t ghcr.io/ever-co/agent-base-vm:2026.11 output-qcow2/
FROM scratch
ARG IMAGE_VERSION
COPY --chown=107:107 ever-agent-base-*.qcow2 /disk/
LABEL org.opencontainers.image.source="https://github.com/ever-co/one" \
      org.opencontainers.image.licenses="Apache-2.0" \
      one.ever.co/image-family="ever-agent-base" \
      one.ever.co/image-version="${IMAGE_VERSION}" \
      one.ever.co/profile="vm" \
      one.ever.co/channel="canary"
