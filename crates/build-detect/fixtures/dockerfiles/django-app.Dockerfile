# syntax=docker/dockerfile:1
# Written by Ever One from the detected build plan (python, django, pip).
# Eject it into the repository to change it; the build then uses your copy.

FROM python:3.12-slim
WORKDIR /app
ENV PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
COPY . .
RUN pip install -r requirements.txt
ENV PORT=8000
EXPOSE 8000
CMD ["sh", "-c", "gunicorn mysite.wsgi --bind 0.0.0.0:8000"]
