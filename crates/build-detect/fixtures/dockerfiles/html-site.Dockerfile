# syntax=docker/dockerfile:1
# Written by Ever One from the detected build plan (static).
# Eject it into the repository to change it; the build then uses your copy.

FROM ghcr.io/ever-co/ever-one-static:prod
COPY . /srv
ENV EVER_STATIC_NOT_FOUND=page
EXPOSE 8080
