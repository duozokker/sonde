//! Newline-delimited JSON-RPC over stdio, or any other byte stream.

use crate::protocol::{
    INTERNAL_ERROR, Incoming, MAX_MESSAGE_BYTES, PARSE_ERROR, RpcError, parse_message,
};
use crate::server::{Connection, McpServer, Transport};
use serde_json::Value;
use sonde_proto::SondeResult;
use std::{collections::HashMap, io, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{Semaphore, mpsc},
    task::{AbortHandle, JoinSet},
};

/// How long running calls may still finish after the client closed its end.
const DRAIN: Duration = Duration::from_secs(5);
/// Requests one client has running at the same time; more wait their turn.
const MAX_RUNNING: usize = 32;
/// Running and waiting requests. Each is held in memory, so more are refused.
const MAX_PENDING: usize = 256;

enum Line {
    Message(Vec<u8>),
    TooLong,
}

/// Next line without its newline, never holding more than the message limit in memory.
async fn next_line(r: &mut (impl AsyncBufRead + Unpin)) -> io::Result<Option<Line>> {
    let (mut line, mut fits, mut any) = (Vec::new(), true, false);
    loop {
        let chunk = r.fill_buf().await?;
        if chunk.is_empty() {
            break;
        }
        any = true;
        let end = chunk.iter().position(|b| *b == b'\n');
        let part = &chunk[..end.unwrap_or(chunk.len())];
        fits &= line.len() + part.len() <= MAX_MESSAGE_BYTES;
        if fits {
            line.extend_from_slice(part);
        }
        let used = end.map_or(chunk.len(), |e| e + 1);
        r.consume(used);
        if end.is_some() {
            break;
        }
    }
    Ok(any.then_some(if fits {
        Line::Message(line)
    } else {
        Line::TooLong
    }))
}

impl McpServer {
    /// Serve this process's stdin and stdout until stdin closes. Nothing else may write
    /// to stdout meanwhile: send logs to stderr.
    pub async fn run_stdio(&self) -> SondeResult<()> {
        self.serve_stream(tokio::io::stdin(), tokio::io::stdout())
            .await
    }

    /// Serve one client over a byte stream, answering requests concurrently.
    pub async fn serve_stream(
        &self,
        reader: impl AsyncRead + Send + Unpin + 'static,
        mut writer: impl AsyncWrite + Send + Unpin + 'static,
    ) -> SondeResult<()> {
        let conn = Arc::new(Connection::new(Transport::Stdio));
        let (lines_tx, mut lines) = mpsc::channel(64);
        let (out, mut out_rx) = mpsc::channel::<Value>(64);
        // Owns the background tasks: they stop when this function returns.
        let mut io_tasks = JoinSet::new();
        io_tasks.spawn(async move {
            let mut reader = BufReader::new(reader);
            while let Ok(Some(line)) = next_line(&mut reader).await {
                if lines_tx.send(line).await.is_err() {
                    break;
                }
            }
        });
        let writing = io_tasks.spawn(async move {
            while let Some(msg) = out_rx.recv().await {
                // Compact JSON has no raw newline, so one message is one line.
                let mut line = msg.to_string();
                line.push('\n');
                if writer.write_all(line.as_bytes()).await.is_err() || writer.flush().await.is_err()
                {
                    break;
                }
            }
        });

        let mut calls: JoinSet<String> = JoinSet::new();
        // Waiting ones included, so that they can be cancelled too.
        let mut running: HashMap<String, AbortHandle> = HashMap::new();
        let slots = Arc::new(Semaphore::new(MAX_RUNNING));
        loop {
            let line = tokio::select! {
                // Finished calls first: they must not count as pending.
                biased;
                Some(done) = calls.join_next() => {
                    if let Ok(key) = done
                        && running.get(&key).is_some_and(AbortHandle::is_finished)
                    {
                        running.remove(&key);
                    }
                    continue;
                }
                () = out.closed() => return Ok(()),
                line = lines.recv() => line,
            };
            let parsed = match line {
                None => break,
                Some(Line::TooLong) => Err(RpcError::new(
                    PARSE_ERROR,
                    "Message too large.",
                    "Send messages of at most 4 MiB.",
                )
                .to_response(&Value::Null)),
                Some(Line::Message(bytes)) if bytes.trim_ascii().is_empty() => continue,
                Some(Line::Message(bytes)) => parse_message(&bytes),
            };
            match parsed {
                Err(response) => _ = out.send(response).await,
                Ok(Incoming::Notification { method, params }) => {
                    if method == "notifications/cancelled"
                        && let Some(id) = params.get("requestId")
                        && let Some(call) = running.remove(&id.to_string())
                    {
                        call.abort();
                    }
                }
                Ok(Incoming::Response) => {}
                Ok(msg @ Incoming::Request { .. }) if is_immediate(&msg) => {
                    if let Some(response) = self.handle(&conn, msg).await {
                        let _ = out.send(response).await;
                    }
                }
                Ok(msg @ Incoming::Request { .. }) => {
                    let Incoming::Request { id, .. } = &msg else {
                        continue;
                    };
                    if calls.len() >= MAX_PENDING {
                        let e = RpcError::new(
                            INTERNAL_ERROR,
                            "Too many requests at once.",
                            "Wait for answers to earlier requests, then retry.",
                        );
                        let _ = out.send(e.to_response(id)).await;
                        continue;
                    }
                    let key = id.to_string();
                    let (server, conn, out, slots, k) = (
                        self.clone(),
                        conn.clone(),
                        out.clone(),
                        slots.clone(),
                        key.clone(),
                    );
                    let call = calls.spawn(async move {
                        // Kept until the answer is on its way. The semaphore is never closed.
                        let _slot = slots.acquire().await;
                        if let Some(response) = server.handle(&conn, msg).await {
                            let _ = out.send(response).await;
                        }
                        k
                    });
                    running.insert(key, call);
                }
            }
        }
        let _ =
            tokio::time::timeout(DRAIN, async { while calls.join_next().await.is_some() {} }).await;
        drop((calls, out));
        // Let queued answers reach the client.
        let _ = tokio::time::timeout(DRAIN, async {
            while !writing.is_finished() && io_tasks.join_next().await.is_some() {}
        })
        .await;
        Ok(())
    }
}

/// Answered before the next message is read: later messages depend on the handshake, and
/// a ping must not wait for a slot.
fn is_immediate(msg: &Incoming) -> bool {
    matches!(msg, Incoming::Request { method, .. } if method == "initialize" || method == "ping")
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]
        /// Lines come out whole however the bytes are chunked.
        #[test]
        fn lines_survive_any_chunking(lines in prop::collection::vec("[^\n]{0,40}", 0..12), chunk in 1usize..17) {
            let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
            let bytes: Vec<u8> = lines.iter().flat_map(|l| format!("{l}\n").into_bytes()).collect();
            let got = rt.block_on(async {
                let mut r = BufReader::with_capacity(chunk, &bytes[..]);
                let mut got = Vec::new();
                while let Some(Line::Message(l)) = next_line(&mut r).await.unwrap() {
                    got.push(String::from_utf8(l).unwrap());
                }
                got
            });
            prop_assert_eq!(got, lines);
        }
    }

    #[tokio::test]
    async fn an_oversized_line_is_skipped_not_buffered() {
        let mut input = vec![b'x'; MAX_MESSAGE_BYTES + 1];
        input.extend_from_slice(b"\nok\n");
        let mut r = BufReader::new(&input[..]);
        assert!(matches!(
            next_line(&mut r).await.unwrap(),
            Some(Line::TooLong)
        ));
        assert!(matches!(next_line(&mut r).await.unwrap(), Some(Line::Message(l)) if l == b"ok"));
        assert!(next_line(&mut r).await.unwrap().is_none());
    }
}
