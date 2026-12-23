//! Blocking IO threads + stdout isolation.
//!
//! Why not use tokio::io::stdin/stdout directly:
//! tokio's Stdin/Stdout hops through the blocking pool on every read and write (a oneshot round trip),
//! adding tens of microseconds per round trip. A pipe is an O(µs) operation; raw fds are enough.
//!
//! The child inherits stderr for logs; only fd0/fd1 are pipes for the protocol. Bun's
//! `console.log` writes to fd1 (the protocol pipe) and would corrupt frames, so generated
//! code and user code in the child must log via `console.error` (fd2) only.

use std::io::{Read, Write};
use std::sync::Arc;

use tokio::sync::{mpsc, Notify};

use crate::rpc::Peer;

/// Frame length cap (defensive only; normal frames are < 200 B)
pub const MAX_FRAME: usize = 64 << 20;

/// Blocking read of one frame: 4-byte little-endian length + body. Returns Ok(None) on EOF.
pub fn read_body_sync<R: std::io::Read>(r: &mut R) -> std::io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    let mut got = 0usize;
    while got < 4 {
        let n = r.read(&mut len[got..])?;
        if n == 0 {
            if got == 0 {
                return Ok(None);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "eof inside header",
            ));
        }
        got += n;
    }
    let total = u32::from_le_bytes(len) as usize;
    if total == 0 || total > MAX_FRAME {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("bad frame length: {total}"),
        ));
    }
    let mut buf = vec![0u8; total];
    r.read_exact(&mut buf)?;
    Ok(Some(buf))
}

/// The only writer: batching + raw write, so frames never interleave and syscalls stay few.
/// `stop` lets the owner drop the child's stdin promptly on shutdown (EOF -> child exits cleanly).
pub fn spawn_writer<W: Write + Send + 'static>(
    mut out: W,
    mut rx: mpsc::Receiver<Vec<u8>>,
    stop: Arc<Notify>,
) -> std::thread::JoinHandle<()> {
    let handle = tokio::runtime::Handle::current();
    std::thread::Builder::new()
        .name("rpc-writer".into())
        .spawn(move || {
            handle.block_on(async move {
                let mut buf: Vec<u8> = Vec::with_capacity(64 * 1024);
                loop {
                    let first = tokio::select! {
                        biased;
                        _ = stop.notified() => break,
                        item = rx.recv() => match item {
                            Some(frame) => frame,
                            None => break,
                        },
                    };
                    buf.clear();
                    buf.extend_from_slice(&first);
                    while let Ok(more) = rx.try_recv() {
                        buf.extend_from_slice(&more);
                        if buf.len() >= 256 * 1024 {
                            break; // do not write too much at once; let the peer drain
                        }
                    }
                    if out.write_all(&buf).is_err() | out.flush().is_err() {
                        break;
                    }
                }
                // Dropping `out` here closes the pipe we own (the child's stdin).
            });
        })
        .expect("spawn writer")
}

/// Reader thread: split frames and dispatch. Responses are handled in place (no hop);
/// requests are handed to tokio inside Peer so handlers can await.
pub fn spawn_reader<R: Read + Send + 'static>(
    peer: Arc<Peer>,
    mut input: R,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("rpc-reader".into())
        .spawn(move || loop {
            match read_body_sync(&mut input) {
                Ok(Some(body)) => peer.dispatch(body),
                Ok(None) => {
                    peer.shutdown("peer EOF");
                    break;
                }
                Err(e) => {
                    eprintln!("[rpc] read error: {e}");
                    peer.shutdown("read error");
                    break;
                }
            }
        })
        .expect("spawn reader")
}
