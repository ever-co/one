//! The ciphertext's way out (decision 11): the archive is written into [`PartWriter`], which
//! `PUT`s each full part to its presigned URL as it fills and hashes every byte on the way. Only
//! ciphertext passes here; One completes the upload from the parts the store holds.

use std::io::{self, Write};
use std::time::Duration;

use sha2::{Digest as _, Sha256};

use crate::plan::PartUrl;

/// How often a part is tried.
const ATTEMPTS: u32 = 4;

/// What was uploaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Uploaded {
    /// Parts `PUT`, numbered from 1.
    pub parts: u32,
    /// Ciphertext bytes.
    pub bytes: u64,
    /// SHA-256 of the ciphertext (lowercase hex).
    pub sha256: String,
}

/// Where one part goes.
pub trait PartSink: Send {
    /// Puts `bytes` to `url`.
    ///
    /// # Errors
    /// Why it did not land (never the URL: it is a credential for that part).
    fn put(&mut self, number: u32, url: &str, bytes: Vec<u8>) -> Result<(), String>;
}

/// `PUT` over HTTP(S), each part tried [`ATTEMPTS`] times.
pub struct HttpSink {
    client: reqwest::blocking::Client,
    pause: Duration,
}

impl HttpSink {
    /// A sink whose part requests time out after `timeout`.
    ///
    /// # Errors
    /// When the HTTP client cannot be set up.
    pub fn new(timeout: Duration) -> Result<Self, String> {
        Ok(Self {
            client: reqwest::blocking::Client::builder()
                .timeout(timeout)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| format!("the HTTP client: {e}"))?,
            pause: Duration::from_secs(1),
        })
    }
}

impl PartSink for HttpSink {
    fn put(&mut self, number: u32, url: &str, bytes: Vec<u8>) -> Result<(), String> {
        let mut last = String::new();
        for attempt in 0..ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(self.pause * 2_u32.pow(attempt - 1));
            }
            match self.client.put(url).body(bytes.clone()).send() {
                Ok(r) if r.status().is_success() => return Ok(()),
                // A refusal the store will repeat (a 4xx other than a throttle): stop now.
                Ok(r) if r.status().is_client_error() && r.status().as_u16() != 429 => {
                    return Err(format!("part {number}: the store answered {}", r.status()));
                }
                Ok(r) => last = format!("the store answered {}", r.status()),
                Err(e) => last = e.without_url().to_string(),
            }
        }
        Err(format!("part {number}: {last}, {ATTEMPTS} times"))
    }
}

/// The archive's writer: full parts go out as they fill.
pub struct PartWriter<S: PartSink> {
    sink: S,
    urls: Vec<PartUrl>,
    part_size: usize,
    buffer: Vec<u8>,
    sent: u32,
    bytes: u64,
    hash: Sha256,
}

impl<S: PartSink> PartWriter<S> {
    /// A writer over `urls`, in parts of `part_size` bytes.
    #[must_use]
    pub fn new(sink: S, urls: Vec<PartUrl>, part_size: u64) -> Self {
        let part_size = usize::try_from(part_size).unwrap_or(usize::MAX);
        Self {
            sink,
            urls,
            buffer: Vec::with_capacity(part_size.min(64 * 1024 * 1024)),
            part_size,
            sent: 0,
            bytes: 0,
            hash: Sha256::new(),
        }
    }

    fn send(&mut self, bytes: Vec<u8>) -> io::Result<()> {
        let index = usize::try_from(self.sent).unwrap_or(usize::MAX);
        let Some(url) = self.urls.get(index) else {
            return Err(io::Error::other(format!(
                "the dump outgrew its {} part URLs (the next run sizes its parts from this one)",
                self.urls.len()
            )));
        };
        let (number, url) = (url.number, url.url.clone());
        self.sink
            .put(number, &url, bytes)
            .map_err(io::Error::other)?;
        self.sent += 1;
        Ok(())
    }

    /// Sends the last part (an archive is never empty: the age header alone is bytes).
    ///
    /// # Errors
    /// The last part not landing.
    pub fn finish(mut self) -> io::Result<Uploaded> {
        if !self.buffer.is_empty() || self.sent == 0 {
            let last = std::mem::take(&mut self.buffer);
            self.send(last)?;
        }
        Ok(Uploaded {
            parts: self.sent,
            bytes: self.bytes,
            sha256: hex::encode(self.hash.finalize()),
        })
    }
}

impl<S: PartSink> Write for PartWriter<S> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let room = self.part_size - self.buffer.len();
        let take = room.min(data.len());
        self.buffer.extend_from_slice(&data[..take]);
        self.hash.update(&data[..take]);
        self.bytes += take as u64;
        if self.buffer.len() == self.part_size {
            let full = std::mem::replace(
                &mut self.buffer,
                Vec::with_capacity(self.part_size.min(64 * 1024 * 1024)),
            );
            self.send(full)?;
        }
        Ok(take)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
