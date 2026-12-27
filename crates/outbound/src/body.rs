//! Response bodies read with a size cap (spec 081 / H60: every provider call has a timeout and a
//! response size cap).
//!
//! `reqwest`'s `bytes()`, `text()` and `json()` read whatever an upstream sends. A caller that
//! opts in reads through [`read_capped`] or [`json_capped`] instead: a declared
//! `Content-Length` over the cap is refused before a byte is read, and an undeclared or lying
//! length is stopped at the first chunk past the cap. [`DEFAULT_BODY_CAP`] fits every API answer a
//! plugin reads today; a caller that pages large listings may pass its own.
//!
//! This is for the allow-listed client of [`crate::builder`]; the public-only client has its own
//! [`crate::public::read_capped`], which also refuses a redirect.

/// The cap a caller gets unless it passes its own: 8 MiB.
pub const DEFAULT_BODY_CAP: usize = 8 * 1024 * 1024;

/// Why a body was not read.
#[derive(Debug, thiserror::Error)]
pub enum BodyError {
    /// The body is larger than the cap (declared, or as it arrived).
    #[error("the response is larger than {cap} bytes")]
    TooLarge {
        /// The cap that was passed.
        cap: usize,
    },
    /// The connection failed while the body was read.
    #[error("the response could not be read: {0}")]
    Read(String),
    /// The body is not the JSON the caller asked for.
    #[error("the response is not the expected JSON: {0}")]
    Json(String),
}

/// Reads `response`'s body, at most `cap` bytes.
///
/// # Errors
/// [`BodyError::TooLarge`] past the cap (the rest is never read); [`BodyError::Read`].
pub async fn read_capped(
    mut response: reqwest::Response,
    cap: usize,
) -> Result<Vec<u8>, BodyError> {
    if response
        .content_length()
        .is_some_and(|declared| declared > u64::try_from(cap).unwrap_or(u64::MAX))
    {
        return Err(BodyError::TooLarge { cap });
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| BodyError::Read(e.without_url().to_string()))?
    {
        if body.len() + chunk.len() > cap {
            return Err(BodyError::TooLarge { cap });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Reads `response`'s body (at most `cap` bytes) as JSON of type `T`.
///
/// # Errors
/// As [`read_capped`], and [`BodyError::Json`] for a body that is not a `T`.
pub async fn json_capped<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
    cap: usize,
) -> Result<T, BodyError> {
    let body = read_capped(response, cap).await?;
    serde_json::from_slice(&body).map_err(|e| BodyError::Json(e.to_string()))
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed unwrap IS the test failing"
)]
mod tests {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::{BodyError, json_capped, read_capped};

    /// Serves one answer with `head` (status line and headers, without the blank line) and `body`.
    async fn serve(head: &'static str, body: Vec<u8>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0_u8; 1024];
                let _ = socket.read(&mut buf).await;
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(b"\r\n\r\n").await;
                let _ = socket.write_all(&body).await;
            }
        });
        format!("http://127.0.0.1:{port}/")
    }

    /// Serves one answer with no declared length whose body never ends (64 KiB at a time until the
    /// reader goes away), counting the bytes it managed to write.
    async fn serve_endless() -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use std::sync::atomic::Ordering;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let sent = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = sent.clone();
        let task = tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0_u8; 1024];
                let _ = socket.read(&mut buf).await;
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
                    .await;
                let chunk = vec![b'z'; 64 * 1024];
                while socket.write_all(&chunk).await.is_ok() {
                    counter.fetch_add(chunk.len(), Ordering::SeqCst);
                }
            }
        });
        (format!("http://127.0.0.1:{port}/"), sent, task)
    }

    /// Spec 081: a body past the cap is refused without being read whole. The stand-in sends
    /// without end, so a reader that read the whole body would never return; this one stops at the
    /// first chunk past the cap. Control: a body one byte under the cap, and one exactly at it,
    /// read whole.
    #[tokio::test]
    async fn a_body_past_the_cap_is_refused_without_being_read_whole() {
        const CAP: usize = 256 * 1024;
        let (url, sent, server) = serve_endless().await;
        let refused = tokio::time::timeout(
            std::time::Duration::from_mins(1),
            read_capped(get(&url).await, CAP),
        )
        .await
        .expect("refused at the cap, not read to an end that never comes");
        assert!(
            matches!(refused, Err(BodyError::TooLarge { cap: CAP })),
            "{refused:?}"
        );
        // The stand-in was still sending when the reader stopped.
        assert!(!server.is_finished() || sent.load(std::sync::atomic::Ordering::SeqCst) > CAP);
        server.abort();

        for size in [CAP - 1, CAP] {
            let url = serve("HTTP/1.1 200 OK\r\nConnection: close", vec![b'u'; size]).await;
            assert_eq!(
                read_capped(get(&url).await, CAP).await.unwrap().len(),
                size,
                "control: {size} bytes against a cap of {CAP}"
            );
        }
        // And one byte over, declared or not, is refused.
        let url = serve("HTTP/1.1 200 OK\r\nConnection: close", vec![b'o'; CAP + 1]).await;
        assert!(matches!(
            read_capped(get(&url).await, CAP).await,
            Err(BodyError::TooLarge { cap: CAP })
        ));
    }

    async fn get(url: &str) -> reqwest::Response {
        reqwest::Client::new().get(url).send().await.unwrap()
    }

    #[tokio::test]
    async fn a_body_under_the_cap_is_read_and_one_over_it_is_refused() {
        let body = br#"{"ok":true}"#.to_vec();
        let url = serve(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11",
            body,
        )
        .await;
        let value: serde_json::Value = json_capped(get(&url).await, 64).await.unwrap();
        assert_eq!(value["ok"], true, "control: under the cap");
        // A declared length over the cap is refused before reading.
        let url = serve("HTTP/1.1 200 OK\r\nContent-Length: 1000", vec![b'x'; 1000]).await;
        assert!(matches!(
            read_capped(get(&url).await, 100).await,
            Err(BodyError::TooLarge { cap: 100 })
        ));
        // No declared length: stopped as it arrives.
        let url = serve("HTTP/1.1 200 OK\r\nConnection: close", vec![b'y'; 5000]).await;
        assert!(matches!(
            read_capped(get(&url).await, 1000).await,
            Err(BodyError::TooLarge { cap: 1000 })
        ));
        let url = serve("HTTP/1.1 200 OK\r\nContent-Length: 5", b"nope!".to_vec()).await;
        assert!(matches!(
            json_capped::<serde_json::Value>(get(&url).await, 100).await,
            Err(BodyError::Json(_))
        ));
    }
}
