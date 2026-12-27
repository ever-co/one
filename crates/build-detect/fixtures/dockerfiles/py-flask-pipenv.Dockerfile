# syntax=docker/dockerfile:1
# Written by Ever One from the detected build plan (python, flask, pipenv).
# Eject it into the repository to change it; the build then uses your copy.

FROM python:3.12-slim
WORKDIR /app
ENV PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
RUN pip install --no-cache-dir pipenv
ENV POETRY_VIRTUALENVS_IN_PROJECT=true PIPENV_VENV_IN_PROJECT=1 PATH=/app/.venv/bin:$PATH
COPY . .
RUN pipenv install --deploy
ENV PORT=8000
EXPOSE 8000
CMD ["sh", "-c", "gunicorn app:app --bind 0.0.0.0:8000"]
