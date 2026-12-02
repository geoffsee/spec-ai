//! ZeroMQ messaging shared by sidecars and their parents.
//!
//! Every message is two frames: `[topic, payload]`. Topics are dotted names
//! (`otlp.traces`, `sidecar.heartbeat`) so subscribers can filter by prefix.
//! Sends never block: when a peer is missing or slow, the message is dropped
//! and counted, because a sidecar must never stall the agent.

use std::fmt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;

/// Topic used by [`Heartbeat`].
pub const HEARTBEAT_TOPIC: &str = "sidecar.heartbeat";

/// Default high-water mark (queued messages per socket).
pub const DEFAULT_HWM: i32 = 10_000;

pub use zmq::{Context, DONTWAIT, Error, POLLIN, PollEvents, SUB};

/// What happened to one send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendOutcome {
    /// Queued for delivery.
    Sent,
    /// Dropped because the queue was full or no peer was connected.
    Dropped,
    /// The socket was already closed.
    Closed,
}

/// Message counters for one socket.
#[derive(Debug, Default)]
pub struct Counters {
    sent: AtomicU64,
    dropped: AtomicU64,
}

impl Counters {
    /// Messages queued so far.
    pub fn sent(&self) -> u64 {
        self.sent.load(Ordering::Relaxed)
    }

    /// Messages dropped so far.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    fn record(&self, outcome: SendOutcome) {
        match outcome {
            SendOutcome::Sent => self.sent.fetch_add(1, Ordering::Relaxed),
            SendOutcome::Dropped | SendOutcome::Closed => {
                self.dropped.fetch_add(1, Ordering::Relaxed)
            },
        };
    }
}

/// A sending socket (PUSH or PUB) that is safe to share across threads.
pub struct Sender {
    socket: Mutex<Option<zmq::Socket>>,
    // Terminating the context is what waits out the linger period and
    // delivers queued messages, so close() drops it explicitly instead of
    // relying on Drop (senders often live in statics that never drop).
    context: Mutex<Option<zmq::Context>>,
    counters: Counters,
    endpoint: String,
}

impl fmt::Debug for Sender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sender")
            .field("endpoint", &self.endpoint)
            .field("sent", &self.counters.sent())
            .field("dropped", &self.counters.dropped())
            .finish()
    }
}

impl Sender {
    /// Connects a PUSH socket to `endpoint` (fan-in to a PULL that binds).
    ///
    /// Connecting succeeds even when nothing listens yet; ZeroMQ reconnects in
    /// the background and queues up to `hwm` messages.
    pub fn push_connect(endpoint: &str, hwm: i32, linger: Duration) -> Result<Self, Error> {
        let context = zmq::Context::new();
        let socket = context.socket(zmq::PUSH)?;
        socket.set_sndhwm(hwm)?;
        socket.set_linger(duration_ms(linger))?;
        socket.set_immediate(false)?;
        socket.connect(endpoint)?;
        Ok(Self::from_parts(context, socket, endpoint))
    }

    /// Binds a PUB socket on `endpoint` (fan-out to any number of SUBs).
    pub fn pub_bind(endpoint: &str, hwm: i32) -> Result<Self, Error> {
        let context = zmq::Context::new();
        Self::pub_bind_in(&context, endpoint, hwm)
    }

    /// Binds a PUB socket in an existing context.
    pub fn pub_bind_in(context: &zmq::Context, endpoint: &str, hwm: i32) -> Result<Self, Error> {
        let socket = context.socket(zmq::PUB)?;
        socket.set_sndhwm(hwm)?;
        socket.set_linger(0)?;
        socket.bind(endpoint)?;
        Ok(Self::from_parts(context.clone(), socket, endpoint))
    }

    fn from_parts(context: zmq::Context, socket: zmq::Socket, endpoint: &str) -> Self {
        Self {
            socket: Mutex::new(Some(socket)),
            context: Mutex::new(Some(context)),
            counters: Counters::default(),
            endpoint: endpoint.to_string(),
        }
    }

    /// Sends `[topic, payload]` without blocking.
    pub fn send(&self, topic: &[u8], payload: &[u8]) -> SendOutcome {
        let guard = self.socket.lock().unwrap_or_else(|p| p.into_inner());
        let outcome = match guard.as_ref() {
            None => SendOutcome::Closed,
            Some(socket) => match socket.send_multipart([topic, payload], zmq::DONTWAIT) {
                Ok(()) => SendOutcome::Sent,
                Err(_) => SendOutcome::Dropped,
            },
        };
        self.counters.record(outcome);
        outcome
    }

    /// Message counters.
    pub fn counters(&self) -> &Counters {
        &self.counters
    }

    /// The endpoint this socket connected or bound to.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Closes the socket and blocks until queued messages are delivered or
    /// the linger time set at creation runs out.
    pub fn close(&self) {
        let socket = self.socket.lock().unwrap_or_else(|p| p.into_inner()).take();
        drop(socket);
        let context = self
            .context
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        drop(context);
    }

    /// The ZeroMQ context for creating sibling sockets; `None` after close.
    pub fn context(&self) -> Option<zmq::Context> {
        self.context
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.close();
    }
}

/// Binds a PULL socket on `endpoint` (fan-in from any number of PUSH peers).
pub fn pull_bind(context: &zmq::Context, endpoint: &str, hwm: i32) -> Result<zmq::Socket, Error> {
    let socket = context.socket(zmq::PULL)?;
    socket.set_rcvhwm(hwm)?;
    socket.set_linger(0)?;
    socket.bind(endpoint)?;
    Ok(socket)
}

/// True when a bind failed because another process owns the endpoint.
pub fn is_address_in_use(error: &Error) -> bool {
    *error == zmq::Error::EADDRINUSE
}

/// Periodic liveness message published on [`HEARTBEAT_TOPIC`].
///
/// Subscribers use it to show whether a sidecar is reachable even when no
/// other traffic flows.
#[derive(Debug)]
pub struct Heartbeat {
    name: String,
    started: Instant,
    interval: Duration,
    last: Option<Instant>,
}

#[derive(Serialize)]
struct HeartbeatPayload<'a, T: Serialize> {
    name: &'a str,
    pid: u32,
    uptime_ms: u128,
    #[serde(flatten)]
    extra: T,
}

impl Heartbeat {
    /// Creates a heartbeat for sidecar `name` sent every `interval`.
    pub fn new(name: impl Into<String>, interval: Duration) -> Self {
        Self {
            name: name.into(),
            started: Instant::now(),
            interval,
            last: None,
        }
    }

    /// Sends a heartbeat if one is due; `extra` fields are merged into the
    /// JSON payload (for example message counters).
    pub fn tick(&mut self, sender: &Sender, extra: impl Serialize) {
        let now = Instant::now();
        if self.last.is_some_and(|last| now - last < self.interval) {
            return;
        }
        self.last = Some(now);
        let payload = HeartbeatPayload {
            name: &self.name,
            pid: std::process::id(),
            uptime_ms: self.started.elapsed().as_millis(),
            extra,
        };
        if let Ok(json) = serde_json::to_vec(&payload) {
            sender.send(HEARTBEAT_TOPIC.as_bytes(), &json);
        }
    }

    /// How long until the next heartbeat is due.
    pub fn until_due(&self) -> Duration {
        match self.last {
            None => Duration::ZERO,
            Some(last) => self.interval.saturating_sub(last.elapsed()),
        }
    }
}

fn duration_ms(duration: Duration) -> i32 {
    i32::try_from(duration.as_millis()).unwrap_or(i32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_push_to_pull_delivers_topic_and_payload() {
        let context = zmq::Context::new();
        let endpoint = "inproc://bus-test";
        let pull = pull_bind(&context, endpoint, DEFAULT_HWM).unwrap();
        let socket = context.socket(zmq::PUSH).unwrap();
        socket.connect(endpoint).unwrap();
        let sender = Sender::from_parts(context.clone(), socket, endpoint);

        assert_eq!(sender.send(b"otlp.traces", b"payload"), SendOutcome::Sent);
        let frames = pull.recv_multipart(0).unwrap();
        assert_eq!(frames, vec![b"otlp.traces".to_vec(), b"payload".to_vec()]);
        assert_eq!(sender.counters().sent(), 1);
    }

    #[test]
    fn test_send_after_close_is_counted_as_dropped() {
        let sender = Sender::push_connect("tcp://127.0.0.1:1", 10, Duration::ZERO).unwrap();
        sender.close();
        assert_eq!(sender.send(b"t", b"p"), SendOutcome::Closed);
        assert_eq!(sender.counters().dropped(), 1);
    }

    #[test]
    fn test_second_bind_reports_address_in_use() {
        let context = zmq::Context::new();
        let _first = pull_bind(&context, "tcp://127.0.0.1:47199", 10).unwrap();
        let Err(err) = pull_bind(&context, "tcp://127.0.0.1:47199", 10) else {
            panic!("second bind should fail");
        };
        assert!(is_address_in_use(&err));
    }
}
