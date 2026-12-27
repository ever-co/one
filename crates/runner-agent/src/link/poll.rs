//! The link's fallback (spec 025 decision 10): the same frames over plain HTTPS, for hosts
//! whose proxy blocks the `WebSocket` upgrade. Up frames go in a `POST` as a JSON array; down
//! frames come back from a long-poll that One answers within the liveness interval (with a
//! `ping` when idle).

use std::collections::VecDeque;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_node_proto::Frame;
use serde_json::{Value, json};

use super::{FrameRx, FrameTx, LinkConfig, WireError};

/// The sending half.
pub(crate) struct PollTx {
    http: reqwest::Client,
    url: String,
    token: String,
    boot: String,
}

/// The receiving half.
pub(crate) struct PollRx {
    http: reqwest::Client,
    url: String,
    token: String,
    boot: String,
    buffer: VecDeque<Frame>,
}

/// The two halves of a long-poll link. Nothing is sent until the session's `hello`.
pub(crate) fn open(cfg: &LinkConfig) -> Result<(PollTx, PollRx), WireError> {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| WireError(e.to_string()))?;
    let url = format!("{}/v1/compute/agent/frames", cfg.url.trim_end_matches('/'));
    Ok((
        PollTx {
            http: http.clone(),
            url: url.clone(),
            token: cfg.token.clone(),
            boot: cfg.boot.clone(),
        },
        PollRx {
            http,
            url,
            token: cfg.token.clone(),
            boot: cfg.boot.clone(),
            buffer: VecDeque::new(),
        },
    ))
}

fn refused(status: reqwest::StatusCode) -> WireError {
    WireError(format!("the platform answered {status}"))
}

#[async_trait]
impl FrameTx for PollTx {
    async fn send(&mut self, frames: &[Frame]) -> Result<(), WireError> {
        let frames = frames
            .iter()
            .map(Frame::to_json)
            .collect::<Result<Vec<Value>, _>>()
            .map_err(|e| WireError(e.to_string()))?;
        let answer = self
            .http
            .post(&self.url)
            .bearer_auth(&self.token)
            .json(&json!({ "boot": self.boot, "frames": frames }))
            .send()
            .await
            .map_err(|e| WireError(e.without_url().to_string()))?;
        if answer.status().is_success() {
            Ok(())
        } else {
            Err(refused(answer.status()))
        }
    }

    async fn close(&mut self) {}
}

#[async_trait]
impl FrameRx for PollRx {
    async fn recv(&mut self) -> Result<Option<Frame>, WireError> {
        loop {
            if let Some(frame) = self.buffer.pop_front() {
                return Ok(Some(frame));
            }
            let answer = self
                .http
                .get(&self.url)
                .query(&[("boot", self.boot.as_str())])
                .bearer_auth(&self.token)
                .send()
                .await
                .map_err(|e| WireError(e.without_url().to_string()))?;
            if !answer.status().is_success() {
                return Err(refused(answer.status()));
            }
            let body: Value = answer
                .json()
                .await
                .map_err(|e| WireError(e.without_url().to_string()))?;
            let frames = body
                .get("frames")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for frame in frames {
                self.buffer
                    .push_back(Frame::from_json(frame).map_err(|e| WireError(e.to_string()))?);
            }
        }
    }
}
