# syntax=docker/dockerfile:1
# Written by Ever One from the detected build plan (rust, cargo).
# Eject it into the repository to change it; the build then uses your copy.

FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked

FROM debian:bookworm-slim
WORKDIR /app
COPY --from=build /src/target/release /app/target/release
ENV PORT=4000
EXPOSE 4000
CMD ["sh", "-c", "./target/release/api-server"]
