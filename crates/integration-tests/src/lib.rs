//! Cross-crate integration tests live in `tests/`. They need `DATABASE_URL` pointing at a
//! disposable Postgres (`just db`); without it they skip with a message rather than fail.
