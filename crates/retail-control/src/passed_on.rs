//! Bytes this process passes on between others: as the server's relay, as a
//! helper node, or as a device that relays. An update waits until they stop,
//! too (`update.rs` of the daemon).

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

static BYTES: AtomicU64 = AtomicU64::new(0);

pub fn add(n: usize) {
    BYTES.fetch_add(n as u64, Ordering::Relaxed);
}

pub fn total() -> u64 {
    BYTES.load(Ordering::Relaxed)
}

/// Counts what is read from it
pub(crate) struct Counted<T>(pub T);

impl<T: AsyncRead + Unpin> AsyncRead for Counted<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let r = Pin::new(&mut self.0).poll_read(cx, buf);
        add(buf.filled().len() - before);
        r
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Counted<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn both_ways_count() {
        let (a, mut client) = tokio::io::duplex(64);
        let (b, mut server) = tokio::io::duplex(64);
        let before = total();
        let copy = tokio::spawn(async move {
            tokio::io::copy_bidirectional(&mut Counted(a), &mut Counted(b)).await
        });
        client.write_all(&[1; 1000]).await.unwrap();
        server.read_exact(&mut [0; 1000]).await.unwrap();
        server.write_all(&[2; 500]).await.unwrap();
        client.read_exact(&mut [0; 500]).await.unwrap();
        // While the connection is still open. Other tests may count, too.
        assert!(total() - before >= 1500);
        drop((client, server));
        copy.await.unwrap().unwrap();
    }
}
