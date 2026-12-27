# syntax=docker/dockerfile:1
# Written by Ever One from the detected build plan (node, express, bun).
# Eject it into the repository to change it; the build then uses your copy.

FROM oven/bun:1
WORKDIR /app
COPY . .
RUN bun install --frozen-lockfile
ENV NODE_ENV=production
ENV PORT=3000
EXPOSE 3000
CMD ["sh", "-c", "bun run start"]
