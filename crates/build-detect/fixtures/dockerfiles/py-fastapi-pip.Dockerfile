# syntax=docker/dockerfile:1
# Written by Ever One from the detected build plan (python, fastapi, pip).
# Eject it into the repository to change it; the build then uses your copy.

FROM python:3.12-slim
WORKDIR /app
ENV PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
COPY . .
RUN pip install -r requirements.txt
ENV PORT=8000
EXPOSE 8000
CMD ["sh", "-c", "uvicorn main:app --host 0.0.0.0 --port 8000"]
