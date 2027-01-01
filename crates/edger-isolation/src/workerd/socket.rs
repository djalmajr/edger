//! A WebSocket of an app (EDG-216): what happens after the app accepted it.
//!
//! The bytes go both ways as they come, and EdgeR does not read them. The slot
//! of the pool is free since the app answered, so `maxProcesses`, `timeout` and
//! `streamTimeout` say nothing about a WebSocket. It counts as one more user of
//! its process ([`Seat`]), which stays while one is open.
//!
//! It ends when one of the sides ends it, when its version is given up (a
//! recycle), and with its process. Then the client sees a connection that broke,
//! and connects again to what answers now.

use std::future::poll_fn;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use edger_core::{BodyStream, IsolationError};
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use super::Seat;
use crate::multiproc::ReceiverBody;

/// Read from the app at a time. An idle WebSocket holds one buffer of this size.
const READ_SIZE: usize = 8 * 1024;
/// Reads that wait for a slow client. After that the app waits too.
const QUEUED_READS: usize = 8;
/// How long the app may leave bytes of the client unread before the process is
/// asked whether it still answers. It goes on waiting when it does.
const UNREAD_LIMIT: Duration = Duration::from_secs(30);
/// How long the app may take to end its side after the client left.
const GOODBYE_LIMIT: Duration = Duration::from_secs(5);

/// The connection of one WebSocket with its process.
pub(super) struct Socket {
    pub(super) connection: Upgraded,
    pub(super) seat: Seat,
}

impl Socket {
    /// Join it with the client, whose bytes come in `client`. What comes back are
    /// the bytes of the app.
    pub(super) fn join(self, client: BodyStream) -> BodyStream {
        let (to_client, from_app) = mpsc::channel(QUEUED_READS);
        tokio::spawn(self.run(client, to_client));
        Box::pin(ReceiverBody(from_app))
    }

    async fn run(
        self,
        mut client: BodyStream,
        to_client: mpsc::Sender<Result<Bytes, IsolationError>>,
    ) {
        let Self { connection, seat } = self;
        let (mut from_app, mut to_app) = tokio::io::split(TokioIo::new(connection));
        let client_sends = async {
            while let Some(Ok(bytes)) = poll_fn(|cx| client.as_mut().poll_next(cx)).await {
                let write = to_app.write_all(&bytes);
                tokio::pin!(write);
                let written = loop {
                    match tokio::time::timeout(UNREAD_LIMIT, &mut write).await {
                        Ok(written) => break written,
                        Err(_) => seat.process.suspect(),
                    }
                };
                if written.is_err() {
                    break;
                }
            }
            // The app learns that the client left, and ends its side.
            let _ = to_app.shutdown().await;
            tokio::time::sleep(GOODBYE_LIMIT).await;
        };
        let app_sends = async {
            let mut buffer = BytesMut::new();
            loop {
                buffer.reserve(READ_SIZE);
                match from_app.read_buf(&mut buffer).await {
                    Ok(0) | Err(_) => return,
                    Ok(_) => seat.process.heard(),
                }
                if to_client.send(Ok(buffer.split().freeze())).await.is_err() {
                    return;
                }
            }
        };
        tokio::select! {
            biased;
            () = seat.taken_back() => {}
            () = app_sends => {}
            // The client cannot be written to.
            () = to_client.closed() => {}
            // It may be in a loop, and there may be no visit to notice it.
            () = client_sends => seat.process.suspect(),
        }
    }
}
