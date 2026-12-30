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
    peer: Arc<Peer>,
    mut out: W,
    mut rx: mpsc::Receiver<Vec<u8>>,
    stop: Arc<Notify>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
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
                    // Try flush even after a failed write, as before; but propagate the failure so
                    // pending calls fail fast and reserved slots are reclaimed instead of hanging
                    // until the timeout while the dead writer silently drops outgoing frames.
                    let write_err = out.write_all(&buf).is_err();
                    let flush_err = out.flush().is_err();
                    if write_err || flush_err {
                        peer.shutdown(if write_err { "write error" } else { "flush error" });
                        break;
                    }
                }
                // Dropping `out` here closes the pipe we own (the child's stdin).
            });
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct BrokenPipe;
    impl Write for BrokenPipe {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "simulated child stdin close",
            ))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn io_threads_report_spawn_errors_instead_of_panicking() {
        let (peer, rx) = Peer::new("test", 4, None, 1);
        let stop = Arc::new(Notify::new());
        let w: std::io::Result<std::thread::JoinHandle<()>> =
            spawn_writer(peer.clone(), std::io::sink(), rx, stop.clone());
        let r: std::io::Result<std::thread::JoinHandle<()>> =
            spawn_reader(peer.clone(), std::io::empty());
        assert!(w.is_ok(), "writer spawn failed: {:?}", w.err());
        assert!(r.is_ok(), "reader spawn failed: {:?}", r.err());
        stop.notify_one();
        w.unwrap().join().unwrap();
        r.unwrap().join().unwrap();
    }

    #[tokio::test]
    async fn writer_failure_shuts_down_peer() {
        let (peer, rx) = Peer::new("test", 4, None, 1);
        let stop = Arc::new(Notify::new());
        let t = spawn_writer(peer.clone(), BrokenPipe, rx, stop.clone()).unwrap();
        peer.start(); // enqueues HI, which triggers the failing write
        let res = tokio::time::timeout(std::time::Duration::from_secs(1), peer.wait_ready()).await;
        assert!(matches!(res, Ok(Err(e)) if e.message.contains("channel closed")));
        t.join().unwrap();
    }

    struct MultiFrameReader {
        data: Vec<u8>,
        pos: usize,
        peer: Arc<Peer>,
        read_after_close: Arc<std::sync::atomic::AtomicBool>,
    }
    impl Read for MultiFrameReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.peer.is_closed() {
                self.read_after_close
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                return Ok(0);
            }
            let n = buf.len().min(self.data.len() - self.pos);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reader_stops_after_fatal_frame_in_same_chunk() {
        let (peer, _rx) = Peer::new("test", 4, None, 1);
        peer.silence();
        let hi = crate::wire::build_hi(&[crate::wire::SigEntry {
            name: "a".into(),
            params: String::new(),
            ret: "v".into(),
        }])
        .unwrap();
        let ack = crate::wire::build_ack(&[]);
        // HI negotiates, second HI shuts down, trailing ACK must never be read/dispatched.
        let mut data = Vec::new();
        data.extend_from_slice(&hi);
        data.extend_from_slice(&hi);
        data.extend_from_slice(&ack);
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader = MultiFrameReader {
            data,
            pos: 0,
            peer: peer.clone(),
            read_after_close: flag.clone(),
        };
        let t = spawn_reader(peer.clone(), reader).unwrap();
        t.join().unwrap();
        assert!(!flag.load(std::sync::atomic::Ordering::SeqCst));
        assert!(peer.is_closed());
        assert_eq!(peer.pending_len(), 0);
    }
}

/// Reader thread: split frames and dispatch. Responses are handled in place (no hop);
/// requests are handed to tokio inside Peer so handlers can await.
pub fn spawn_reader<R: Read + Send + 'static>(
    peer: Arc<Peer>,
    mut input: R,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("rpc-reader".into())
        .spawn(move || loop {
            // A bad frame or EOF shuts the endpoint down; stop before dispatching further frames
            // (a single read chunk may contain more frames queued behind the fatal one).
            // A bad frame or EOF shuts the endpoint down; stop before dispatching further frames
            // (a single read chunk may contain more frames queued behind the fatal one).
            if peer.is_closed() {
                break;
            }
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
}
