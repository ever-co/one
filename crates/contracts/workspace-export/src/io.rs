//! The plumbing between the layers: a bounded channel that turns the tar builder's writes into the
//! compressor's reads, hashing and counting adapters, and the adapters that keep `ruzstd`'s encoder
//! (which panics on an I/O error) away from any error.

use std::cell::Cell;
use std::io::{self, Read, Write};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};

use sha2::{Digest as _, Sha256};

use crate::Check;

/// Chunks of this size travel between the tar thread and the compressor.
pub(crate) const CHUNK: usize = 64 * 1024;

/// The tar thread's end: buffers [`CHUNK`]s and sends them; a gone receiver is `BrokenPipe`.
pub(crate) struct ChannelWriter {
    tx: SyncSender<Vec<u8>>,
    buf: Vec<u8>,
}

impl ChannelWriter {
    pub(crate) fn new(tx: SyncSender<Vec<u8>>) -> Self {
        Self {
            tx,
            buf: Vec::with_capacity(CHUNK),
        }
    }

    fn send(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(CHUNK));
        self.tx
            .send(chunk)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the compressor stopped"))
    }
}

impl Write for ChannelWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= CHUNK {
            self.send()?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.send()
    }
}

/// The compressor's end: never an error (`ruzstd` would panic); a closed channel or an abort is
/// the end of the stream, and the caller tells the two apart by the tar thread's result.
pub(crate) struct ChannelReader {
    rx: Receiver<Vec<u8>>,
    chunk: Vec<u8>,
    pos: usize,
    abort: Arc<AtomicBool>,
}

impl ChannelReader {
    pub(crate) fn new(rx: Receiver<Vec<u8>>, abort: Arc<AtomicBool>) -> Self {
        Self {
            rx,
            chunk: Vec::new(),
            pos: 0,
            abort,
        }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.abort.load(Ordering::Relaxed) {
                return Ok(0);
            }
            if self.pos < self.chunk.len() {
                let n = out.len().min(self.chunk.len() - self.pos);
                out[..n].copy_from_slice(&self.chunk[self.pos..self.pos + n]);
                self.pos += n;
                return Ok(n);
            }
            match self.rx.recv() {
                Ok(chunk) => {
                    self.chunk = chunk;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
    }
}

/// The compressor's drain: the first error is kept and raises the abort flag; later writes are
/// swallowed so the encoder finishes without panicking.
pub(crate) struct AbortOnError<W: Write> {
    pub(crate) inner: W,
    pub(crate) error: Option<io::Error>,
    abort: Arc<AtomicBool>,
}

impl<W: Write> AbortOnError<W> {
    pub(crate) fn new(inner: W, abort: Arc<AtomicBool>) -> Self {
        Self {
            inner,
            error: None,
            abort,
        }
    }
}

impl<W: Write> Write for AbortOnError<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.error.is_none()
            && let Err(e) = self.inner.write_all(data)
        {
            self.error = Some(e);
            self.abort.store(true, Ordering::Relaxed);
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.error.is_none()
            && let Err(e) = self.inner.flush()
        {
            self.error = Some(e);
            self.abort.store(true, Ordering::Relaxed);
        }
        Ok(())
    }
}

/// Hashes and counts what passes through a writer.
pub(crate) struct HashWriter<W: Write> {
    pub(crate) inner: W,
    pub(crate) hash: Sha256,
    pub(crate) bytes: u64,
}

impl<W: Write> HashWriter<W> {
    pub(crate) fn new(inner: W) -> Self {
        Self {
            inner,
            hash: Sha256::new(),
            bytes: 0,
        }
    }

    pub(crate) fn finish(self) -> (W, String, u64) {
        (self.inner, hex::encode(self.hash.finalize()), self.bytes)
    }
}

impl<W: Write> Write for HashWriter<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(data)?;
        self.hash.update(&data[..n]);
        self.bytes += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// The running SHA-256 and count of a [`HashReader`], shared with whoever owns the reader.
#[derive(Clone, Default)]
pub(crate) struct Tally(Rc<std::cell::RefCell<(Sha256, u64)>>);

impl Tally {
    /// Bytes counted so far.
    pub(crate) fn bytes(&self) -> u64 {
        self.0.borrow().1
    }

    pub(crate) fn finish(&self) -> (String, u64) {
        let (hash, bytes) = &*self.0.borrow();
        (hex::encode(hash.clone().finalize()), *bytes)
    }
}

/// Hashes and counts what is read through it.
pub(crate) struct HashReader<R: Read> {
    pub(crate) inner: R,
    tally: Tally,
}

impl<R: Read> HashReader<R> {
    pub(crate) fn new(inner: R, tally: Tally) -> Self {
        Self { inner, tally }
    }
}

impl<R: Read> Read for HashReader<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(out)?;
        let (hash, bytes) = &mut *self.tally.0.borrow_mut();
        hash.update(&out[..n]);
        *bytes += n as u64;
        Ok(n)
    }
}

/// The first layer that failed, shared by the layers of one read.
pub(crate) type FirstFailure = Rc<Cell<Option<Check>>>;

/// Records which layer failed first (the deepest one, since errors travel up), so an error the tar
/// reader reports is attributed to the layer that caused it.
pub(crate) struct Layer<R: Read> {
    pub(crate) inner: R,
    check: Check,
    first: FirstFailure,
}

impl<R: Read> Layer<R> {
    pub(crate) fn new(inner: R, check: Check, first: FirstFailure) -> Self {
        Self {
            inner,
            check,
            first,
        }
    }
}

impl<R: Read> Read for Layer<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.inner.read(out).inspect_err(|_| {
            if self.first.get().is_none() {
                self.first.set(Some(self.check));
            }
        })
    }
}
