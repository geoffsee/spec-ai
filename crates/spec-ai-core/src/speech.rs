//! Local speech playback shared by the CLI and TUI.

use crate::config::TtsConfig;
use std::sync::Mutex;
use tokio::sync::{broadcast, mpsc, oneshot};

#[cfg(all(target_os = "macos", feature = "speech"))]
mod local;
#[cfg(all(target_os = "macos", feature = "speech"))]
mod native;

#[derive(Debug)]
enum Request {
    Prepare(TtsConfig),
    Speak(
        TtsConfig,
        String,
        Option<oneshot::Sender<Result<(), String>>>,
    ),
    Stop,
    Shutdown(oneshot::Sender<()>),
}

struct Worker {
    tx: mpsc::UnboundedSender<Request>,
    task: tokio::task::JoinHandle<()>,
}

/// Owns one resident synthesizer and at most one active utterance.
///
/// Construction does not require a Tokio runtime. Work starts lazily on the
/// first command; dropping the controller cancels playback and releases the model.
pub struct SpeechController {
    worker: Mutex<Option<Worker>>,
    errors: broadcast::Sender<String>,
}

impl Default for SpeechController {
    fn default() -> Self {
        Self {
            worker: Mutex::new(None),
            errors: broadcast::channel(16).0,
        }
    }
}

impl SpeechController {
    /// Receive speech failures without printing into a terminal UI.
    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.errors.subscribe()
    }

    /// Load the model when speech is enabled.
    pub fn prepare(&self, config: &TtsConfig) {
        self.send(Request::Prepare(config.clone()));
    }

    /// Replace any current utterance with this response.
    pub fn speak(&self, config: &TtsConfig, text: &str) {
        if !text.trim().is_empty() {
            self.send(Request::Speak(config.clone(), text.to_string(), None));
        }
    }

    /// Stop playback, cancel inference, and release the model.
    pub fn stop(&self) {
        if let Some(worker) = self.worker.lock().expect("speech worker lock").as_ref() {
            let _ = worker.tx.send(Request::Stop);
        }
    }

    /// Speak and await playback, so one-shot commands do not exit mid-utterance.
    pub async fn speak_and_wait(&self, config: &TtsConfig, text: &str) -> Result<(), String> {
        if text.trim().is_empty() {
            return Ok(());
        }
        let (tx, rx) = oneshot::channel();
        self.send(Request::Speak(config.clone(), text.to_string(), Some(tx)));
        rx.await
            .unwrap_or_else(|_| Err("Speech was interrupted".into()))
    }

    /// Cancel playback and await model release.
    pub async fn shutdown(&self) {
        let worker = self.worker.lock().expect("speech worker lock").take();
        if let Some(worker) = worker {
            let (tx, rx) = oneshot::channel();
            let _ = worker.tx.send(Request::Shutdown(tx));
            let _ = rx.await;
            let _ = worker.task.await;
        }
    }

    fn send(&self, request: Request) {
        let mut guard = self.worker.lock().expect("speech worker lock");
        if guard.is_none() {
            let Ok(runtime) = tokio::runtime::Handle::try_current() else {
                let _ = self.errors.send("Speech requires an async runtime".into());
                return;
            };
            let (tx, rx) = mpsc::unbounded_channel();
            let errors = self.errors.clone();
            *guard = Some(Worker {
                tx,
                task: runtime.spawn(run(rx, errors)),
            });
        }
        if let Some(worker) = guard.as_ref() {
            let _ = worker.tx.send(request);
        }
    }
}

impl Drop for SpeechController {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.get_mut().expect("speech worker lock").take() {
            worker.task.abort();
        }
    }
}

async fn run(mut rx: mpsc::UnboundedReceiver<Request>, errors: broadcast::Sender<String>) {
    #[cfg(all(target_os = "macos", feature = "speech"))]
    {
        local::run(&mut rx, &errors).await;
    }
    #[cfg(not(all(target_os = "macos", feature = "speech")))]
    {
        while let Some(request) = rx.recv().await {
            match request {
                Request::Shutdown(done) => {
                    let _ = done.send(());
                    break;
                },
                Request::Speak(config, text, done) => {
                    let _ = (config, text);
                    let error = "Local speech requires macOS and the speech feature".to_string();
                    let _ = errors.send(error.clone());
                    if let Some(done) = done {
                        let _ = done.send(Err(error));
                    }
                },
                Request::Prepare(config) => {
                    let _ = config;
                    let _ =
                        errors.send("Local speech requires macOS and the speech feature".into());
                },
                Request::Stop => {},
            }
        }
    }
}
