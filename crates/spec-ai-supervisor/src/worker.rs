//! The worker side of the guardian protocol.
//!
//! A worker owns no credentials or durable state. It handshakes with the
//! guardian over its stdin/stdout, receives its initialization body, and
//! sends requests (model calls, tool calls, approvals) that the parent
//! answers. If the guardian goes away, the worker exits: its stdin is the
//! guardian's lifeline.

use serde_json::Value;
use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};

use crate::PROTOCOL_VERSION;
use crate::contract::JobId;
use crate::ipc::{self, SeqState};
use crate::protocol::{ToWorkerMsg, WorkerMsg};

/// Exit code used when the guardian disappears.
pub const EXIT_GUARDIAN_LOST: i32 = 75;

/// Initialization received after the handshake.
#[derive(Debug, Clone)]
pub struct WorkerInit {
    /// The job this worker runs.
    pub job_id: JobId,
    /// Body produced by the parent's launch preparer.
    pub body: Value,
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>;

/// Connection to the guardian.
pub struct WorkerClient {
    out: Mutex<Option<mpsc::UnboundedSender<WorkerMsg>>>,
    writer: Mutex<Option<std::thread::JoinHandle<()>>>,
    pending: Pending,
    next_id: AtomicU64,
    finished: Arc<AtomicBool>,
}

/// A request could not be answered.
#[derive(Debug, thiserror::Error)]
#[error("guardian connection closed")]
pub struct ConnectionClosed;

impl WorkerClient {
    /// Takes over stdin/stdout, performs the handshake, and waits for
    /// initialization.
    #[cfg(unix)]
    pub fn connect() -> io::Result<(Self, WorkerInit)> {
        let (rd, wr) = ipc::take_stdio_channel()?;
        Self::connect_over(rd, wr, true)
    }

    /// Handshakes over explicit streams. When `exit_on_loss` is set, losing
    /// the guardian ends the process.
    pub fn connect_over<R, W>(
        mut rd: R,
        mut wr: W,
        exit_on_loss: bool,
    ) -> io::Result<(Self, WorkerInit)>
    where
        R: io::Read + Send + 'static,
        W: io::Write + Send + 'static,
    {
        let out_state = SeqState::new();
        let in_state = SeqState::new();
        ipc::write_frame(
            &mut wr,
            &out_state,
            &WorkerMsg::Hello {
                version: PROTOCOL_VERSION,
            },
        )
        .map_err(io::Error::other)?;
        let init = match ipc::read_frame::<ToWorkerMsg, _>(&mut rd, &in_state) {
            Ok(Some(frame)) => match frame.msg {
                ToWorkerMsg::Init { job_id, body } => WorkerInit { job_id, body },
                ToWorkerMsg::Reply { .. } => {
                    return Err(io::Error::other("expected init, got reply"));
                }
            },
            Ok(None) => return Err(io::Error::other("guardian closed before init")),
            Err(e) => return Err(io::Error::other(e)),
        };
        let pending: Pending = Arc::default();
        let reader_pending = pending.clone();
        let finished = Arc::new(AtomicBool::new(false));
        let reader_finished = finished.clone();
        std::thread::Builder::new()
            .name("worker-from-guardian".into())
            .spawn(move || {
                loop {
                    match ipc::read_frame::<ToWorkerMsg, _>(&mut rd, &in_state) {
                        Ok(Some(frame)) => {
                            if let ToWorkerMsg::Reply { request_id, body } = frame.msg {
                                let waiter = reader_pending.lock().unwrap().remove(&request_id);
                                if let Some(tx) = waiter {
                                    let _ = tx.send(body);
                                }
                            }
                        }
                        Ok(None) | Err(_) => {
                            reader_pending.lock().unwrap().clear();
                            // After the final result the guardian may close the
                            // pipe first; that is a normal exit, not a lost guardian.
                            if exit_on_loss && !reader_finished.load(Ordering::SeqCst) {
                                std::process::exit(EXIT_GUARDIAN_LOST);
                            }
                            return;
                        }
                    }
                }
            })?;
        let (tx, rx) = mpsc::unbounded_channel();
        let writer = ipc::spawn_writer_unbounded("worker-to-guardian", wr, out_state, rx);
        Ok((
            Self {
                out: Mutex::new(Some(tx)),
                writer: Mutex::new(Some(writer)),
                pending,
                next_id: AtomicU64::new(1),
                finished,
            },
            init,
        ))
    }

    fn send(&self, msg: WorkerMsg) -> Result<(), ConnectionClosed> {
        self.out
            .lock()
            .unwrap()
            .as_ref()
            .ok_or(ConnectionClosed)?
            .send(msg)
            .map_err(|_| ConnectionClosed)
    }

    /// Sends a request and waits for the parent's reply.
    pub async fn request(&self, body: Value) -> Result<Value, ConnectionClosed> {
        let request_id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(request_id, tx);
        if let Err(e) = self.send(WorkerMsg::Request { request_id, body }) {
            self.pending.lock().unwrap().remove(&request_id);
            return Err(e);
        }
        rx.await.map_err(|_| ConnectionClosed)
    }

    /// Records an event in the parent's durable transcript.
    pub fn event(&self, body: Value) -> Result<(), ConnectionClosed> {
        self.send(WorkerMsg::Event { body })
    }

    /// Sends the final result and flushes the channel.
    pub fn finish(&self, body: Value) -> Result<(), ConnectionClosed> {
        self.finished.store(true, Ordering::SeqCst);
        let sent = self.send(WorkerMsg::Result { body });
        self.close();
        sent
    }

    /// Reports an unrecoverable error and flushes the channel.
    pub fn fail(&self, message: String) -> Result<(), ConnectionClosed> {
        self.finished.store(true, Ordering::SeqCst);
        let sent = self.send(WorkerMsg::Error { message });
        self.close();
        sent
    }

    fn close(&self) {
        self.out.lock().unwrap().take();
        if let Some(writer) = self.writer.lock().unwrap().take() {
            let _ = writer.join();
        }
    }
}
