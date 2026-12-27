# syntax=docker/dockerfile:1
# Written by Ever One from the detected build plan (node, express, npm).
# Eject it into the repository to change it; the build then uses your copy.

FROM node:22-bookworm-slim
WORKDIR /app
COPY . .
RUN npm ci
ENV NODE_ENV=production
ENV PORT=4000
EXPOSE 4000
CMD ["sh", "-c", "npm start"]
