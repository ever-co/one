# The container that starts the machine of the agent runtime's e2e (../run.sh): QEMU, the Ubuntu 26.04
# cloud image our machine image is built on (agent-base/versions.lock.toml [images.ubuntu_cloud]), and a
# disk with the pinned harnesses of the test image. Needs /dev/kvm at run time.
ARG TOOLS_IMAGE
FROM ${TOOLS_IMAGE} AS tools

FROM ubuntu:26.04 AS vm
ARG CLOUD_IMAGE_URL
ARG CLOUD_IMAGE_SHA256
RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      ca-certificates curl e2fsprogs genisoimage qemu-system-x86 qemu-utils \
 && curl -fsSL "${CLOUD_IMAGE_URL}" -o /base.img \
 && echo "${CLOUD_IMAGE_SHA256}  /base.img" | sha256sum -c - \
# The package the machine image installs for the harness's sandbox, for a machine without a network.
 && mkdir /packages && cd /packages && apt-get download bubblewrap && chmod -R a+rX /packages \
 && rm -rf /var/lib/apt/lists/*
# /disk is the tools disk itself, which the machine mounts at /tools: /disk/bin/node is /tools/bin/node there.
# The harnesses are linked from their packages in the machine (inside.sh), not copied from npm's links.
COPY --from=tools /usr/local/bin/node /disk/bin/
COPY --from=tools /usr/local/lib/node_modules /disk/lib/node_modules
COPY --from=tools /opt/ever-cc-bridge /disk/ever-cc-bridge
COPY --from=tools /usr/lib/x86_64-linux-gnu/libatomic.so.1 /disk/lib/
COPY deploy/docker/agent-base/files /disk/agent-base/files
COPY deploy/docker/agent-base/tests/harness-sandbox.sh deploy/docker/agent-base/scripts/seal-mount-points.sh \
  /disk/agent-base/
COPY deploy/docker/instance-e2e/vm/inside.sh deploy/docker/instance-e2e/vm/boot-check.sh /disk/
RUN mv /packages /disk/packages \
 && truncate -s 3G /tools.img && mke2fs -q -t ext4 -d /disk /tools.img && rm -rf /disk
COPY deploy/docker/instance-e2e/vm/boot.sh /boot.sh
CMD ["/boot.sh"]
