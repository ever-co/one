# syntax=docker/dockerfile:1
# Written by Ever One from the detected build plan (php, composer).
# Eject it into the repository to change it; the build then uses your copy.

FROM php:8.2-cli
WORKDIR /app
RUN apt-get update && apt-get install -y --no-install-recommends git unzip && rm -rf /var/lib/apt/lists/*
COPY --from=composer:2 /usr/bin/composer /usr/bin/composer
COPY . .
RUN composer install --no-dev --optimize-autoloader --no-interaction
ENV PORT=8080
EXPOSE 8080
CMD ["sh", "-c", "php artisan serve --host 0.0.0.0 --port $PORT"]
