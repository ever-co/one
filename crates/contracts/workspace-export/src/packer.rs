//! [`Packer`]: the export format written entry by entry (spec 036 / H15 decision 11), for an
//! archive whose content is not a tree on disk: a database dump read from a pipe, a volume
//! stream, a small JSON document. The format is [`crate::pack`]'s (tar → zstd → age), so
//! [`crate::verify_in`], `reencrypt` and `unpack` read it unchanged; age carries several
//! recipients natively.
//!
//! The tar is written on the caller's thread into a bounded channel, and a compressor thread runs
//! zstd and age into `out`, so a few chunks are in memory at a time: a stream is cut into entries of
//! at most `chunk` bytes (`<name>.part-00001`, …), each read into memory once so its header can
//! carry its size, and a restore concatenates the entries in order.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::sync_channel;
use std::thread::JoinHandle;

use crate::io::{AbortOnError, ChannelReader, ChannelWriter, HashWriter};
use crate::pack::{TarFigures, walk};
use crate::{FORMAT, Manifest, PackError, parse_recipient};

/// The tar side, written on the caller's thread.
type Tar = tar::Builder<HashWriter<ChannelWriter>>;

/// What the compressor thread answers: `out`, and the SHA-256 of what it wrote.
type Compressed<W> = io::Result<(W, String)>;

/// An archive in the export format, written entry by entry. [`Packer::finish`] answers the
/// manifest; dropping a `Packer` unfinished stops the compressor, and the bytes written so far are
/// not a valid archive.
pub struct Packer<W: Write + Send + 'static> {
    tar: Option<Tar>,
    compressor: Option<JoinHandle<Compressed<W>>>,
    figures: TarFigures,
    abort: Arc<AtomicBool>,
}

impl<W: Write + Send + 'static> std::fmt::Debug for Packer<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Packer")
            .field("files", &self.figures.file_count)
            .field("bytes", &self.figures.bytes)
            .finish_non_exhaustive()
    }
}

/// An entry name: relative, of normal components (`dump/main`, `meta/backup.json`).
fn checked(name: &str) -> Result<PathBuf, PackError> {
    let path = PathBuf::from(name);
    let normal = path.components().all(|c| matches!(c, Component::Normal(_)));
    if name.is_empty() || !normal {
        return Err(PackError::Source(io::Error::other(format!(
            "`{name}` is not a relative entry name"
        ))));
    }
    Ok(path)
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A write that failed: the compressor stopped (its error is the output's, said by `finish`) or the
/// source failed.
fn failed(e: io::Error) -> PackError {
    if e.kind() == io::ErrorKind::BrokenPipe {
        PackError::Output(e)
    } else {
        PackError::Source(e)
    }
}

/// Reads until `buf` is full or `reader` ends: the bytes read.
fn fill(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match reader.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(read) => n += read,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

impl<W: Write + Send + 'static> Packer<W> {
    /// An archive for `recipients` (age X25519, each able to decrypt it alone) written into `out`.
    ///
    /// # Errors
    /// [`PackError::Recipient`] for no recipient or one that does not parse; the compressor's
    /// thread not starting.
    pub fn new(recipients: &[&str], out: W) -> Result<Self, PackError> {
        if recipients.is_empty() {
            return Err(PackError::Recipient("no recipient".into()));
        }
        let parsed = recipients
            .iter()
            .map(|r| parse_recipient(r))
            .collect::<Result<Vec<_>, _>>()
            .map_err(PackError::Recipient)?;
        let abort = Arc::new(AtomicBool::new(false));
        let (tx, rx) = sync_channel::<Vec<u8>>(32);
        let reader = ChannelReader::new(rx, abort.clone());
        let stop = abort.clone();
        let compressor = std::thread::Builder::new()
            .name("packer".into())
            .spawn(move || -> Compressed<W> {
                let encryptor = age::Encryptor::with_recipients(
                    parsed.iter().map(|r| r as &dyn age::Recipient),
                )
                .map_err(|e| io::Error::other(e.to_string()))?;
                let stream = encryptor.wrap_output(HashWriter::new(out))?;
                let mut drain = AbortOnError::new(stream, stop);
                ruzstd::encoding::compress(
                    reader,
                    &mut drain,
                    ruzstd::encoding::CompressionLevel::Fastest,
                );
                if let Some(error) = drain.error {
                    return Err(error);
                }
                let (out, sha256, _) = drain.inner.finish()?.finish();
                Ok((out, sha256))
            })
            .map_err(PackError::Output)?;
        let mut tar = tar::Builder::new(HashWriter::new(ChannelWriter::new(tx)));
        tar.follow_symlinks(false);
        tar.mode(tar::HeaderMode::Complete);
        Ok(Self {
            tar: Some(tar),
            compressor: Some(compressor),
            figures: TarFigures::default(),
            abort,
        })
    }

    fn tar(&mut self) -> Result<&mut Tar, PackError> {
        self.tar
            .as_mut()
            .ok_or_else(|| PackError::Output(io::Error::other("the archive is finished")))
    }

    /// Adds the tree at `path` under the entry `name`, as [`crate::pack`] adds a root (the same
    /// exclusions; a file that changes size while it is read fails the pack).
    ///
    /// # Errors
    /// A bad name, `path` not a directory, reading the tree, the compressor stopping.
    pub fn add_dir(&mut self, name: &str, path: &Path) -> Result<&mut Self, PackError> {
        let entry = checked(name)?;
        if !fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
            return Err(PackError::Source(io::Error::other(format!(
                "`{}` is not a directory",
                path.display()
            ))));
        }
        let Some(tar) = self.tar.as_mut() else {
            return Err(PackError::Output(io::Error::other(
                "the archive is finished",
            )));
        };
        let added = tar
            .append_dir(&entry, path)
            .and_then(|()| walk(tar, path, &entry, &mut self.figures));
        added.map_err(failed)?;
        Ok(self)
    }

    /// Adds one entry holding `bytes` (a small document: `meta/backup.json`).
    ///
    /// # Errors
    /// A bad name, the compressor stopping.
    pub fn add_bytes(&mut self, name: &str, bytes: &[u8]) -> Result<&mut Self, PackError> {
        let entry = checked(name)?;
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(bytes.len() as u64);
        header.set_mode(0o600);
        header.set_mtime(now());
        let added = self.tar()?.append_data(&mut header, &entry, bytes);
        added.map_err(failed)?;
        self.figures.file_count += 1;
        self.figures.bytes += bytes.len() as u64;
        Ok(self)
    }

    /// Adds what `reader` gives until it ends, cut into entries of at most `chunk` bytes
    /// (`<name>.part-00001`, …; at least one, empty when the stream is): the number of entries.
    ///
    /// # Errors
    /// A bad name or a zero `chunk`, reading the stream, the compressor stopping.
    pub fn add_stream(
        &mut self,
        name: &str,
        mut reader: impl Read,
        chunk: usize,
    ) -> Result<u32, PackError> {
        checked(name)?;
        if chunk == 0 {
            return Err(PackError::Source(io::Error::other("a zero chunk size")));
        }
        let mut buf = vec![0_u8; chunk];
        let mut parts = 0_u32;
        loop {
            let n = fill(&mut reader, &mut buf).map_err(PackError::Source)?;
            if n == 0 && parts > 0 {
                break;
            }
            parts += 1;
            self.add_bytes(&format!("{name}.part-{parts:05}"), &buf[..n])?;
            if n < chunk {
                break;
            }
        }
        Ok(parts)
    }

    /// Ends the archive: the manifest, and `out` back.
    ///
    /// # Errors
    /// [`PackError::Output`] when writing `out` failed at any point (the bytes written are not a
    /// valid archive).
    pub fn finish(mut self) -> Result<(Manifest, W), PackError> {
        let tar = self
            .tar
            .take()
            .ok_or_else(|| PackError::Output(io::Error::other("the archive is finished")))?;
        let closed = tar.into_inner().and_then(|hashed| {
            let (mut sink, sha256_tar, _) = hashed.finish();
            sink.flush()?;
            Ok(sha256_tar)
        });
        let compressed = self
            .compressor
            .take()
            .map(JoinHandle::join)
            .ok_or_else(|| PackError::Output(io::Error::other("no compressor")))?
            .map_err(|_| PackError::Output(io::Error::other("the compressor panicked")))?;
        let (out, sha256_ciphertext) = compressed.map_err(PackError::Output)?;
        let sha256_tar = closed.map_err(PackError::Output)?;
        let figures = std::mem::take(&mut self.figures);
        Ok((
            Manifest {
                file_count: figures.file_count,
                bytes: figures.bytes,
                sha256_tar,
                sha256_ciphertext,
                git_heads: figures.git_heads,
                skipped: figures.skipped,
                format: FORMAT.to_owned(),
            },
            out,
        ))
    }
}

impl<W: Write + Send + 'static> Drop for Packer<W> {
    fn drop(&mut self) {
        // Unfinished: the compressor stops at its next read instead of waiting for more.
        if self.compressor.is_some() {
            self.abort.store(true, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests;
