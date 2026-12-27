# syntax=docker/dockerfile:1
# Written by Ever One from the detected build plan (elixir, mix).
# Eject it into the repository to change it; the build then uses your copy.

FROM elixir:1.17
WORKDIR /app
ENV MIX_ENV=prod
RUN mix local.hex --force && mix local.rebar --force
COPY . .
RUN mix deps.get --only prod
RUN mix compile && mix assets.deploy
ENV PORT=4000
EXPOSE 4000
CMD ["sh", "-c", "mix phx.server"]
