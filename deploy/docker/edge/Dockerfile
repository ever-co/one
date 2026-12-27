# The node's edge (spec 027 / H06): the stock Caddy image the agent runs today,
# with two modules built in, both Apache-2.0: a rate limiter (github.com/mholt/caddy-ratelimit),
# so a route's rate limits apply on nodes, and the layer-4 app (github.com/mholt/caddy-l4), for
# TCP and UDP routes on node ports (decision 16). Every input is pinned: the builder and the base
# by digest, Caddy by version, the modules by commit. Built and pushed by `k8s-build-edge.yml`;
# the agent names the pushed image by digest (crates/runner-agent/src/edge/container.rs). The
# image stays private (spec 001 D19): nodes pull it with the just-in-time pull credential they
# get for any private image.
FROM caddy:2.11.9-builder@sha256:cda07fe9d82728c7ac44d844306d435e98131423dc7b114f05a8a8ecfff94707 AS build
RUN xcaddy build v2.11.9 \
      --with github.com/mholt/caddy-ratelimit@5625512f24f6f59d6f64fb3aafe5eecff0b286db \
      --with github.com/mholt/caddy-l4@1353123db5e20715b645f93874218821b42630a9

FROM caddy:2.11.9@sha256:4e2425f6009577e7c651010f16679c28f7d12df3e7b1914f941a7a3370746b3c
# The builder's binary carries the file capability `cap_net_bind_service+ep`: it starts only where
# that capability is granted, as the agent's edge container does (all others dropped).
COPY --from=build /usr/bin/caddy /usr/bin/caddy
# The modules are in, and nothing else of the stock image changed.
RUN caddy list-modules --packages > /tmp/modules \
 && grep -q '^http.handlers.rate_limit ' /tmp/modules \
 && grep -q '^layer4 ' /tmp/modules \
 && grep -q '^layer4.handlers.proxy ' /tmp/modules \
 && grep -q '^layer4.handlers.tls ' /tmp/modules \
 && grep -q '^layer4.matchers.tls ' /tmp/modules \
 && rm /tmp/modules \
 && caddy version | grep -q '^v2.11.9'
LABEL org.opencontainers.image.title="ever-one-edge" \
      org.opencontainers.image.description="Caddy 2.11.9 with the rate-limit and layer-4 modules, for Ever One's node edge" \
      org.opencontainers.image.licenses="Apache-2.0"
