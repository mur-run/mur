//! The process's stdin, read on a plain OS thread.
//!
//! `tokio::io::stdin()` reads on tokio's blocking pool, where a read cannot be
//! cancelled, and dropping a tokio runtime waits for that pool. A parent that
//! kept the pipe open therefore kept a stopped agent alive after it had
//! released `running.lock`. A plain thread is not waited for: it ends with the
//! process. The pool is still waited for, on purpose — bounding the whole
//! teardown instead could cut a turn track's promote mid-write.

use std::io::Read;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use tokio::io::{AsyncRead, ReadBuf};
use tokio::sync::mpsc;

/// Bytes taken per read.
const CHUNK_BYTES: usize = 8 * 1024;
/// Chunks read ahead of the consumer; past this the thread stops reading, so
/// a flooding peer meets pipe backpressure rather than growing our memory.
const CHUNKS_AHEAD: usize = 4;

/// Async view of a blocking reader that lives on its own thread.
pub struct ThreadReader {
    chunks: mpsc::Receiver<std::io::Result<Vec<u8>>>,
    current: Vec<u8>,
    pos: usize,
}

/// Start reading the process's stdin.
pub fn stdin() -> std::io::Result<ThreadReader> {
    spawn("stdin-reader", std::io::stdin())
}

fn spawn(name: &str, mut source: impl Read + Send + 'static) -> std::io::Result<ThreadReader> {
    let (tx, chunks) = mpsc::channel(CHUNKS_AHEAD);
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let mut buf = vec![0u8; CHUNK_BYTES];
            loop {
                let item = match source.read(&mut buf) {
                    Ok(0) => return,
                    Ok(n) => Ok(buf[..n].to_vec()),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => Err(e),
                };
                let failed = item.is_err();
                // A send error means the transport is gone.
                if tx.blocking_send(item).is_err() || failed {
                    return;
                }
            }
        })?;
    Ok(ThreadReader {
        chunks,
        current: Vec::new(),
        pos: 0,
    })
}

impl AsyncRead for ThreadReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.pos == self.current.len() {
            match ready!(self.chunks.poll_recv(cx)) {
                Some(Ok(chunk)) => {
                    self.current = chunk;
                    self.pos = 0;
                }
                Some(Err(e)) => return Poll::Ready(Err(e)),
                // The thread is done: end of input.
                None => return Poll::Ready(Ok(())),
            }
        }
        let n = out.remaining().min(self.current.len() - self.pos);
        out.put_slice(&self.current[self.pos..self.pos + n]);
        self.pos += n;
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn delivers_every_byte_in_order_then_eof() {
        // Not a multiple of the chunk size, and more than the read-ahead.
        let input: Vec<u8> = (0..CHUNK_BYTES * (CHUNKS_AHEAD + 3) + 17)
            .map(|i| (i % 251) as u8)
            .collect();
        let mut reader = spawn("t", std::io::Cursor::new(input.clone())).unwrap();
        let mut got = Vec::new();
        reader.read_to_end(&mut got).await.unwrap();
        assert!(got == input, "bytes were lost or reordered");
    }

    #[tokio::test]
    async fn a_read_error_reaches_the_consumer() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::ConnectionReset.into())
            }
        }
        let mut reader = spawn("t", Broken).unwrap();
        let err = reader.read_u8().await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::ConnectionReset);
    }
}
