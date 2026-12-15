//! Byte-stream view of a binary websocket: the SPICE protocol rides on it
//! with arbitrary frame boundaries, so reads are buffered across frames.

use std::{
    io,
    pin::Pin,
    task::{Context, Poll, ready},
};

use futures_util::{Sink, Stream};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{Bytes, Error as WsError, Message},
};

/// Callers must `flush()` after writing: `poll_write` queues the frame and only tries a
/// best-effort flush, so a write may otherwise sit in the websocket buffer.
pub struct SpiceStream {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    /// Unread tail of the last binary frame.
    pending: Bytes,
}

impl SpiceStream {
    pub fn new(ws: WebSocketStream<MaybeTlsStream<TcpStream>>) -> Self {
        Self {
            ws,
            pending: Bytes::new(),
        }
    }
}

fn io_err(e: WsError) -> io::Error {
    io::Error::other(e)
}

impl AsyncRead for SpiceStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        while this.pending.is_empty() {
            match ready!(Pin::new(&mut this.ws).poll_next(cx)) {
                Some(Ok(Message::Binary(b))) => this.pending = b,
                // Close frame or closed transport: EOF.
                Some(Ok(Message::Close(_)))
                | None
                | Some(Err(WsError::ConnectionClosed | WsError::AlreadyClosed)) => {
                    return Poll::Ready(Ok(()));
                }
                // Ping/pong/text: ignored (tungstenite queues the pong reply itself).
                Some(Ok(_)) => {}
                Some(Err(e)) => return Poll::Ready(Err(io_err(e))),
            }
        }
        let n = buf.remaining().min(this.pending.len());
        buf.put_slice(&this.pending.split_to(n));
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for SpiceStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let ws = &mut self.ws;
        ready!(Pin::new(&mut *ws).poll_ready(cx)).map_err(io_err)?;
        Pin::new(&mut *ws)
            .start_send(Message::Binary(Bytes::copy_from_slice(buf)))
            .map_err(io_err)?;
        // Best effort so a write is not left sitting in the buffer; poll_flush finishes it.
        let _ = Pin::new(ws).poll_flush(cx);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.ws).poll_flush(cx).map_err(io_err)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.ws).poll_close(cx).map_err(io_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    async fn pair() -> (SpiceStream, WebSocketStream<TcpStream>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", l.local_addr().unwrap());
        let server = tokio::spawn(async move {
            tokio_tungstenite::accept_async(l.accept().await.unwrap().0)
                .await
                .unwrap()
        });
        let (ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        (SpiceStream::new(ws), server.await.unwrap())
    }

    #[tokio::test]
    async fn reads_span_and_split_frames() {
        let (mut c, mut s) = pair().await;
        for m in [
            Message::Binary("ab".into()),
            Message::Ping("p".into()),
            Message::Binary("cde".into()),
            Message::Binary("".into()),
            Message::Binary("fghij".into()),
            Message::Close(None),
        ] {
            s.send(m).await.unwrap();
        }
        let mut one = [0u8; 1];
        c.read_exact(&mut one).await.unwrap(); // splits the first frame
        assert_eq!(&one, b"a");
        let mut four = [0u8; 4];
        c.read_exact(&mut four).await.unwrap(); // spans three frames
        assert_eq!(&four, b"bcde");
        let mut rest = Vec::new();
        c.read_to_end(&mut rest).await.unwrap(); // Close -> EOF
        assert_eq!(rest, b"fghij");
    }

    #[tokio::test]
    async fn each_write_is_one_binary_frame() {
        let (mut c, mut s) = pair().await;
        c.write_all(b"xy").await.unwrap();
        c.write_all(b"z").await.unwrap();
        c.flush().await.unwrap();
        for want in ["xy", "z"] {
            match s.next().await.unwrap().unwrap() {
                Message::Binary(b) => assert_eq!(&b[..], want.as_bytes()),
                m => panic!("unexpected {m:?}"),
            }
        }
    }
}
