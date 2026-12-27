# syntax=docker/dockerfile:1
# Written by Ever One from the detected build plan (go, go).
# Eject it into the repository to change it; the build then uses your copy.

FROM golang:1.22-bookworm AS build
WORKDIR /src
ENV CGO_ENABLED=0
COPY . .
RUN go mod download
RUN go build -o bin/app .

FROM debian:bookworm-slim
WORKDIR /app
COPY --from=build /src /app
ENV PORT=8080
EXPOSE 8080
CMD ["sh", "-c", "./bin/app --listen :8080"]
