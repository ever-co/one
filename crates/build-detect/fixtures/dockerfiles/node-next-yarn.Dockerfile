# syntax=docker/dockerfile:1
# Written by Ever One from the detected build plan (node, nextjs, yarn).
# Eject it into the repository to change it; the build then uses your copy.

FROM node:22-bookworm-slim
WORKDIR /app
RUN corepack enable
COPY . .
RUN yarn install --frozen-lockfile
RUN yarn build
ENV NODE_ENV=production
ENV PORT=3000
EXPOSE 3000
CMD ["sh", "-c", "yarn start"]
