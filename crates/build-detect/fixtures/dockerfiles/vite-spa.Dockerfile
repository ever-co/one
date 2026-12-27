# syntax=docker/dockerfile:1
# Written by Ever One from the detected build plan (node, vite, pnpm).
# Eject it into the repository to change it; the build then uses your copy.

FROM node:22-bookworm-slim AS build
WORKDIR /app
RUN corepack enable
COPY . .
RUN pnpm install --frozen-lockfile
RUN pnpm run build

FROM ghcr.io/ever-co/ever-one-static:prod
COPY --from=build /app/dist /srv
ENV EVER_STATIC_NOT_FOUND=spa EVER_STATIC_IMMUTABLE="/assets/*"
EXPOSE 8080
