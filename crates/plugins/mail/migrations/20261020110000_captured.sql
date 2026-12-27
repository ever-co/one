-- Captured mail (development / end-to-end tests only; the plugin refuses `capture` off loopback).
CREATE TABLE IF NOT EXISTS p_mail.captured (
    id          BIGSERIAL   PRIMARY KEY,
    recipient   TEXT        NOT NULL,
    subject     TEXT        NOT NULL,
    text_body   TEXT        NOT NULL,
    html_body   TEXT        NOT NULL,
    tag         TEXT,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS captured_recipient ON p_mail.captured (recipient, id DESC);
