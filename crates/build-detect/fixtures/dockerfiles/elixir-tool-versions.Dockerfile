# syntax=docker/dockerfile:1
# Written by Ever One from the detected build plan (elixir, mix).
# Eject it into the repository to change it; the build then uses your copy.

FROM elixir:1.16
WORKDIR /app
ENV MIX_ENV=prod
RUN mix local.hex --force && mix local.rebar --force
COPY . .
RUN mix deps.get --only prod
RUN mix compile
ENV PORT=4000
EXPOSE 4000
CMD ["sh", "-c", "mix run --no-halt"]
