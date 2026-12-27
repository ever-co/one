# syntax=docker/dockerfile:1
# Written by Ever One from the detected build plan (ruby, bundler).
# Eject it into the repository to change it; the build then uses your copy.

FROM ruby:3.3-slim
WORKDIR /app
RUN apt-get update && apt-get install -y --no-install-recommends build-essential libpq-dev && rm -rf /var/lib/apt/lists/*
ENV RAILS_ENV=production RACK_ENV=production BUNDLE_WITHOUT=development:test
COPY . .
RUN bundle install
RUN bundle exec rails assets:precompile
ENV PORT=3000
EXPOSE 3000
CMD ["sh", "-c", "bundle exec rails server -b 0.0.0.0 -p $PORT"]
