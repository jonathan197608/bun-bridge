//! 阻塞 IO 线程 + stdout 隔离。
//!
//! 为什么不直接用 tokio::io::stdin/stdout：
//! tokio 的 Stdin/Stdout 每次读写都要过一次 blocking 线程池（oneshot 来回），
//! 单次往返会多出几十微秒。管道本身是 O(µs) 的操作，走裸 fd 就够了。
//!
//! 另外 dup2 把 fd1 指向 stderr：业务代码里任何 println! 都落到日志里，
//! 不可能污染协议通道。这是本方案唯一让人放心的做法。

use std::io::{Read, Write};
use std::sync::Arc;

use tokio::sync::mpsc;

use crate::rpc::Peer;

/// 帧长上限（只作防御；正常帧 < 200 B）
pub const MAX_FRAME: usize = 64 << 20;

/// 裸阻塞读一帧：4 B 小端长度 + body。EOF 返回 Ok(None)。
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

/// 唯一的写者：合批 + 裸 write，避免帧交错、避免 syscall 风暴
pub fn spawn_writer<W: Write + Send + 'static>(
    mut out: W,
    mut rx: mpsc::Receiver<Vec<u8>>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("rpc-writer".into())
        .spawn(move || {
            let mut buf: Vec<u8> = Vec::with_capacity(64 * 1024);
            while let Some(first) = rx.blocking_recv() {
                buf.clear();
                buf.extend_from_slice(&first);
                while let Ok(more) = rx.try_recv() {
                    buf.extend_from_slice(&more);
                    if buf.len() >= 256 * 1024 {
                        break; // 单次不要写太大，给对端留出读取机会
                    }
                }
                if out.write_all(&buf).is_err() | out.flush().is_err() {
                    break;
                }
            }
        })
        .expect("spawn writer")
}

/// 读线程：切帧 + 直接分发。响应在当前线程就地处理（零跳），
/// 请求由 Peer 内部丢到 tokio 上（handler 才能 await）。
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
