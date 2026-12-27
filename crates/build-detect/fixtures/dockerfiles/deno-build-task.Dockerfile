# syntax=docker/dockerfile:1
# Written by Ever One from the detected build plan (deno, deno).
# Eject it into the repository to change it; the build then uses your copy.

FROM denoland/deno:2.1.4
WORKDIR /app
COPY . .
RUN deno cache main.ts
RUN deno task build
ENV PORT=3000
EXPOSE 3000
CMD ["sh", "-c", "deno task start"]
