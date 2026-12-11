//! Child side of the sidecar contract.

use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;

use crate::{ENV_NAME, ENV_SUPERVISED, READY_PREFIX};

/// Tracks whether the parent process is still alive.
///
/// Under a parent, a background thread reads stdin until end-of-file and then
/// marks the lifeline dead. Run standalone (for example from a shell), the
/// lifeline stays alive until the process is stopped.
#[derive(Debug, Clone)]
pub struct Lifeline {
    alive: Arc<AtomicBool>,
}

impl Lifeline {
    /// Starts watching the parent when running supervised.
    pub fn watch() -> Self {
        let alive = Arc::new(AtomicBool::new(true));
        if is_supervised() {
            let flag = alive.clone();
            std::thread::Builder::new()
                .name("sidecar-lifeline".into())
                .spawn(move || {
                    let mut sink = [0u8; 256];
                    let mut stdin = std::io::stdin().lock();
                    while matches!(stdin.read(&mut sink), Ok(n) if n > 0) {}
                    flag.store(false, Ordering::SeqCst);
                })
                .expect("spawn lifeline thread");
        }
        Self { alive }
    }

    /// Returns false once the parent has gone away.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }
}

/// True when this process was started by a sidecar parent.
pub fn is_supervised() -> bool {
    std::env::var(ENV_SUPERVISED).as_deref() == Ok("1")
}

/// The name the parent gave this sidecar, if supervised.
pub fn sidecar_name() -> Option<String> {
    std::env::var(ENV_NAME).ok()
}

/// Prints the ready line the parent waits for.
pub fn announce_ready(payload: &impl Serialize) {
    let json = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{READY_PREFIX}{json}");
    let _ = stdout.flush();
}
