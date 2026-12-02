//! Versioned, length-prefixed, sequenced frames over private pipes.
//!
//! Each frame is a big-endian `u32` length followed by a JSON body
//! `{v, seq, ack, msg}`. `seq` starts at 1 and increases by one per frame;
//! a reader rejects gaps, duplicates, oversize frames, unknown versions, and
//! truncated bodies as malformed. `ack` piggybacks the last sequence number
//! the sender has received from its peer.
//!
//! Pipes are reliable and ordered, so frames are never retransmitted. What
//! the protocol guarantees is that control traffic is never *silently*
//! dropped: senders apply backpressure through bounded queues instead of
//! discarding, and any corruption ends the channel with an explicit error.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use thiserror::Error;

use crate::PROTOCOL_VERSION;

/// Largest accepted frame body.
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// A frame on the wire.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Frame<T> {
    /// Protocol version.
    pub v: u16,
    /// Sender sequence number.
    pub seq: u64,
    /// Last sequence number received from the peer.
    pub ack: u64,
    /// Payload.
    pub msg: T,
}

/// IPC failures.
#[derive(Debug, Error)]
pub enum IpcError {
    /// Underlying I/O failure.
    #[error("ipc i/o: {0}")]
    Io(#[from] io::Error),
    /// The frame exceeds [`MAX_FRAME_BYTES`].
    #[error("frame of {0} bytes exceeds the limit")]
    TooLarge(usize),
    /// The body could not be decoded or was truncated.
    #[error("malformed frame: {0}")]
    Malformed(String),
    /// The peer speaks another protocol version.
    #[error("unsupported protocol version {0}")]
    Version(u16),
    /// A frame arrived out of sequence.
    #[error("frame out of sequence: expected {expected}, got {got}")]
    Sequence {
        /// Expected sequence number.
        expected: u64,
        /// Received sequence number.
        got: u64,
    },
}

impl IpcError {
    /// Whether the error is a protocol violation rather than plain I/O.
    pub fn is_protocol_violation(&self) -> bool {
        !matches!(self, IpcError::Io(_))
    }
}

/// Sequence bookkeeping shared by a reader/writer pair.
#[derive(Debug, Clone, Default)]
pub struct SeqState {
    received: Arc<AtomicU64>,
    sent: Arc<AtomicU64>,
}

impl SeqState {
    /// A fresh state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Last sequence number received.
    pub fn last_received(&self) -> u64 {
        self.received.load(Ordering::SeqCst)
    }

    /// Last sequence number sent.
    pub fn last_sent(&self) -> u64 {
        self.sent.load(Ordering::SeqCst)
    }
}

/// Encodes one frame, assigning the next sequence number.
pub fn encode<T: Serialize>(state: &SeqState, msg: &T) -> Result<Vec<u8>, IpcError> {
    #[derive(Serialize)]
    struct Out<'a, T> {
        v: u16,
        seq: u64,
        ack: u64,
        msg: &'a T,
    }
    // A single writer owns each state, so load-then-store cannot race; the
    // number is only consumed once the frame is known to be sendable.
    let seq = state.last_sent() + 1;
    let body = serde_json::to_vec(&Out {
        v: PROTOCOL_VERSION,
        seq,
        ack: state.last_received(),
        msg,
    })
    .map_err(|e| IpcError::Malformed(e.to_string()))?;
    if body.len() > MAX_FRAME_BYTES {
        return Err(IpcError::TooLarge(body.len()));
    }
    state.sent.store(seq, Ordering::SeqCst);
    let mut out = Vec::with_capacity(body.len() + 4);
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

fn check_len(len: usize) -> Result<(), IpcError> {
    if len > MAX_FRAME_BYTES {
        Err(IpcError::TooLarge(len))
    } else {
        Ok(())
    }
}

/// Decodes a body and enforces version and sequence.
pub fn decode<T: DeserializeOwned>(state: &SeqState, body: &[u8]) -> Result<Frame<T>, IpcError> {
    let frame: Frame<T> =
        serde_json::from_slice(body).map_err(|e| IpcError::Malformed(e.to_string()))?;
    if frame.v != PROTOCOL_VERSION {
        return Err(IpcError::Version(frame.v));
    }
    let expected = state.last_received() + 1;
    if frame.seq != expected {
        return Err(IpcError::Sequence {
            expected,
            got: frame.seq,
        });
    }
    state.received.store(frame.seq, Ordering::SeqCst);
    Ok(frame)
}

/// Reads one frame from a blocking reader. `Ok(None)` means clean EOF at a
/// frame boundary.
pub fn read_frame<T: DeserializeOwned, R: Read>(
    reader: &mut R,
    state: &SeqState,
) -> Result<Option<Frame<T>>, IpcError> {
    let mut len_buf = [0u8; 4];
    let mut filled = 0;
    while filled < 4 {
        match reader.read(&mut len_buf[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err(IpcError::Malformed("truncated length prefix".into())),
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {},
            Err(e) => return Err(e.into()),
        }
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    check_len(len)?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            IpcError::Malformed("truncated frame body".into())
        } else {
            IpcError::Io(e)
        }
    })?;
    decode(state, &body).map(Some)
}

/// Writes one frame to a blocking writer and flushes it.
pub fn write_frame<T: Serialize, W: Write>(
    writer: &mut W,
    state: &SeqState,
    msg: &T,
) -> Result<(), IpcError> {
    let bytes = encode(state, msg)?;
    writer.write_all(&bytes)?;
    writer.flush()?;
    Ok(())
}

/// Reads one frame from an async reader.
pub async fn read_frame_async<T, R>(
    reader: &mut R,
    state: &SeqState,
) -> Result<Option<Frame<T>>, IpcError>
where
    T: DeserializeOwned,
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let mut len_buf = [0u8; 4];
    let mut filled = 0;
    while filled < 4 {
        match reader.read(&mut len_buf[filled..]).await? {
            0 if filled == 0 => return Ok(None),
            0 => return Err(IpcError::Malformed("truncated length prefix".into())),
            n => filled += n,
        }
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    check_len(len)?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await.map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            IpcError::Malformed("truncated frame body".into())
        } else {
            IpcError::Io(e)
        }
    })?;
    decode(state, &body).map(Some)
}

/// Writes one frame to an async writer and flushes it.
pub async fn write_frame_async<T, W>(
    writer: &mut W,
    state: &SeqState,
    msg: &T,
) -> Result<(), IpcError>
where
    T: Serialize,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncWriteExt;
    let bytes = encode(state, msg)?;
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

/// Spawns a thread that reads frames from `reader` into a bounded channel.
/// The thread ends at EOF, on the first error (which it forwards), or when
/// the receiver is dropped. Backpressure: a full channel blocks the reader,
/// which in turn blocks the peer's writes; nothing is dropped.
pub fn spawn_reader<T, R>(
    name: &str,
    mut reader: R,
    state: SeqState,
    tx: tokio::sync::mpsc::Sender<Result<T, IpcError>>,
) -> std::thread::JoinHandle<()>
where
    T: DeserializeOwned + Send + 'static,
    R: Read + Send + 'static,
{
    std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            loop {
                match read_frame::<T, _>(&mut reader, &state) {
                    Ok(Some(frame)) => {
                        if tx.blocking_send(Ok(frame.msg)).is_err() {
                            return;
                        }
                    },
                    Ok(None) => return,
                    Err(e) => {
                        let _ = tx.blocking_send(Err(e));
                        return;
                    },
                }
            }
        })
        .expect("spawn ipc reader thread")
}

/// Spawns a thread that writes every message from `rx` as a frame. Dropping
/// all senders flushes and closes the pipe.
pub fn spawn_writer<T, W>(
    name: &str,
    mut writer: W,
    state: SeqState,
    mut rx: tokio::sync::mpsc::Receiver<T>,
) -> std::thread::JoinHandle<()>
where
    T: Serialize + Send + 'static,
    W: Write + Send + 'static,
{
    std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            while let Some(msg) = rx.blocking_recv() {
                if write_frame(&mut writer, &state, &msg).is_err() {
                    return;
                }
            }
        })
        .expect("spawn ipc writer thread")
}

/// Like [`spawn_writer`], fed by an unbounded channel so senders never block
/// (used where sends happen under a lock and must keep their order).
pub fn spawn_writer_unbounded<T, W>(
    name: &str,
    mut writer: W,
    state: SeqState,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<T>,
) -> std::thread::JoinHandle<()>
where
    T: Serialize + Send + 'static,
    W: Write + Send + 'static,
{
    std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            while let Some(msg) = rx.blocking_recv() {
                if write_frame(&mut writer, &state, &msg).is_err() {
                    return;
                }
            }
        })
        .expect("spawn ipc writer thread")
}

/// Takes over this process's stdin/stdout as a private IPC channel.
///
/// The returned descriptors are duplicates marked close-on-exec, so children
/// never inherit them (and cannot keep the parent's lifeline open). Fd 0 is
/// replaced with `/dev/null` and fd 1 with stderr, so stray prints from
/// library code cannot corrupt the channel.
#[cfg(unix)]
pub fn take_stdio_channel() -> io::Result<(std::fs::File, std::fs::File)> {
    use std::os::fd::FromRawFd;
    // SAFETY: plain descriptor manipulation on fds this process owns; every
    // return value is checked before use and ownership of the duplicates is
    // transferred to `File` exactly once.
    unsafe {
        let rd = libc::fcntl(0, libc::F_DUPFD_CLOEXEC, 3);
        if rd < 0 {
            return Err(io::Error::last_os_error());
        }
        let wr = libc::fcntl(1, libc::F_DUPFD_CLOEXEC, 3);
        if wr < 0 {
            libc::close(rd);
            return Err(io::Error::last_os_error());
        }
        let devnull = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
        if devnull >= 0 {
            libc::dup2(devnull, 0);
            libc::close(devnull);
        }
        libc::dup2(2, 1);
        Ok((
            std::fs::File::from_raw_fd(rd),
            std::fs::File::from_raw_fd(wr),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_roundtrip_and_acks() {
        let tx_state = SeqState::new();
        let mut buf = Vec::new();
        write_frame(&mut buf, &tx_state, &"one").unwrap();
        write_frame(&mut buf, &tx_state, &"two").unwrap();
        let rx_state = SeqState::new();
        let mut cursor = std::io::Cursor::new(buf);
        let a: Frame<String> = read_frame(&mut cursor, &rx_state).unwrap().unwrap();
        let b: Frame<String> = read_frame(&mut cursor, &rx_state).unwrap().unwrap();
        assert_eq!((a.seq, a.msg.as_str()), (1, "one"));
        assert_eq!((b.seq, b.msg.as_str()), (2, "two"));
        assert!(
            read_frame::<String, _>(&mut cursor, &rx_state)
                .unwrap()
                .is_none()
        );
        assert_eq!(rx_state.last_received(), 2);
    }

    #[test]
    fn test_rejects_gaps_duplicates_and_versions() {
        let state = SeqState::new();
        let mut buf = Vec::new();
        write_frame(&mut buf, &state, &1u8).unwrap();
        let rx = SeqState::new();
        // Duplicate delivery of the same frame.
        let mut twice = buf.clone();
        twice.extend_from_slice(&buf);
        let mut cursor = std::io::Cursor::new(twice);
        read_frame::<u8, _>(&mut cursor, &rx).unwrap();
        assert!(matches!(
            read_frame::<u8, _>(&mut cursor, &rx),
            Err(IpcError::Sequence {
                expected: 2,
                got: 1
            })
        ));
        let body = br#"{"v":99,"seq":1,"ack":0,"msg":1}"#;
        let mut bad = (body.len() as u32).to_be_bytes().to_vec();
        bad.extend_from_slice(body);
        assert!(matches!(
            read_frame::<u8, _>(&mut std::io::Cursor::new(bad), &SeqState::new()),
            Err(IpcError::Version(99))
        ));
    }

    #[test]
    fn test_rejects_oversize_truncated_and_garbage() {
        let huge = ((MAX_FRAME_BYTES + 1) as u32).to_be_bytes().to_vec();
        assert!(matches!(
            read_frame::<u8, _>(&mut std::io::Cursor::new(huge), &SeqState::new()),
            Err(IpcError::TooLarge(_))
        ));
        let mut truncated = 10u32.to_be_bytes().to_vec();
        truncated.extend_from_slice(b"abc");
        assert!(matches!(
            read_frame::<u8, _>(&mut std::io::Cursor::new(truncated), &SeqState::new()),
            Err(IpcError::Malformed(_))
        ));
        let mut garbage = 3u32.to_be_bytes().to_vec();
        garbage.extend_from_slice(b"{{{");
        let err =
            read_frame::<u8, _>(&mut std::io::Cursor::new(garbage), &SeqState::new()).unwrap_err();
        assert!(err.is_protocol_violation());
    }
}
