use super::Request;
use anyhow::{Context, Result, anyhow, ensure};
use rodio::Source;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio::sync::{broadcast, mpsc};

const RATE: u32 = 24_000;

pub(super) async fn run(
    rx: &mut mpsc::UnboundedReceiver<Request>,
    errors: &broadcast::Sender<String>,
) {
    let mut native = super::native::Native::default();
    let mut pending = rx.recv().await;
    while let Some(request) = pending.take() {
        match request {
            Request::Stop => native.close().await,
            Request::Shutdown(done) => {
                native.close().await;
                let _ = done.send(());
                return;
            }
            request => {
                let (request, done) = match request {
                    Request::Speak(config, text, done) => {
                        (Request::Speak(config, text, None), done)
                    }
                    request => (request, None),
                };
                let mut replacement = None;
                let result = {
                    let operation = async {
                        match request {
                            Request::Prepare(config) => match config.provider.as_str() {
                                "lfm-rust" => native.ready(&config).await,
                                "say" => {
                                    native.close().await;
                                    Ok(())
                                }
                                other => Err(unsupported(other)),
                            },
                            Request::Speak(config, text, _) => match config.provider.as_str() {
                                "lfm-rust" => native.speak(&config, &text).await,
                                "say" => {
                                    native.close().await;
                                    legacy_say(&text).await
                                }
                                other => Err(unsupported(other)),
                            },
                            _ => unreachable!(),
                        }
                    };
                    tokio::pin!(operation);
                    tokio::select! {
                        result = &mut operation => Some(result),
                        request = rx.recv() => {
                            replacement = Some(request);
                            None
                        }
                    }
                };
                // A dropped operation cancels playback and its PCM bridge.
                // Await acknowledgement before admitting a replacement utterance.
                native.cancel_active().await;
                if let Some(done) = done {
                    let outcome = match &result {
                        Some(Ok(())) => Ok(()),
                        Some(Err(error)) => Err(format!("{error:#}")),
                        None => Err("Speech was interrupted".into()),
                    };
                    let _ = done.send(outcome);
                }
                if let Some(Err(error)) = result {
                    let message = format!("{error:#}");
                    tracing::warn!(error = %message, "Speech failed");
                    let _ = errors.send(message);
                    native.close().await;
                }
                if let Some(request) = replacement {
                    pending = request;
                    if pending.is_none() {
                        break;
                    }
                    continue;
                }
            }
        }
        pending = rx.recv().await;
    }
    native.close().await;
}

fn unsupported(provider: &str) -> anyhow::Error {
    if provider == "lfm" {
        anyhow!("The Python LFM voice service was removed; set audio.tts.provider = \"lfm-rust\"")
    } else {
        anyhow!("Unknown TTS provider {provider:?}; use lfm-rust or say")
    }
}

async fn legacy_say(text: &str) -> Result<()> {
    let mut child = Command::new("say")
        .arg("--")
        .arg(text)
        .kill_on_drop(true)
        .spawn()
        .context("Could not start legacy say")?;
    ensure!(child.wait().await?.success(), "Legacy say failed");
    Ok(())
}

pub(super) struct Playback {
    tx: Option<mpsc::Sender<Vec<f32>>>,
    cancelled: Arc<AtomicBool>,
    task: Option<tokio::task::JoinHandle<Result<()>>>,
}

impl Playback {
    pub(super) fn new() -> Self {
        let (tx, rx) = mpsc::channel(4);
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = cancelled.clone();
        let rendered = Arc::new(AtomicUsize::new(0));
        let started = Instant::now();
        let task = tokio::task::spawn_blocking(move || {
            let mut stream = rodio::OutputStreamBuilder::open_default_stream()
                .context("Could not open audio output")?;
            stream.log_on_drop(false);
            let sink = rodio::Sink::connect_new(stream.mixer());
            sink.append(PcmSource {
                rx,
                cancelled: flag.clone(),
                samples: Vec::new().into_iter(),
                rendered: rendered.clone(),
                started,
            });
            while !sink.empty() && !flag.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(10));
            }
            if !flag.load(Ordering::Relaxed) {
                // The final samples have reached the output callback, but the
                // device still has a short buffer to drain before stream teardown.
                for _ in 0..20 {
                    if flag.load(Ordering::Relaxed) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            tracing::info!(
                rendered_audio_s = rendered.load(Ordering::Relaxed) as f64 / f64::from(RATE),
                cancelled = flag.load(Ordering::Relaxed),
                "Native speech output stopped"
            );
            sink.stop();
            Ok(())
        });
        Self {
            tx: Some(tx),
            cancelled,
            task: Some(task),
        }
    }

    pub(super) async fn send(&self, samples: Vec<f32>) -> Result<()> {
        self.tx
            .as_ref()
            .context("Audio player closed")?
            .send(samples)
            .await
            .context("Audio player stopped")
    }

    pub(super) async fn finish(&mut self) -> Result<()> {
        self.tx.take();
        if let Some(task) = self.task.take() {
            task.await.context("Audio player task failed")??;
        }
        Ok(())
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

struct PcmSource {
    rx: mpsc::Receiver<Vec<f32>>,
    cancelled: Arc<AtomicBool>,
    samples: std::vec::IntoIter<f32>,
    rendered: Arc<AtomicUsize>,
    started: Instant,
}

impl Iterator for PcmSource {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        if self.cancelled.load(Ordering::Relaxed) {
            return None;
        }
        let sample = if let Some(sample) = self.samples.next() {
            sample
        } else {
            match self.rx.try_recv() {
                Ok(samples) => {
                    self.samples = samples.into_iter();
                    self.samples.next()?
                }
                Err(mpsc::error::TryRecvError::Empty) => return Some(0.0),
                Err(mpsc::error::TryRecvError::Disconnected) => return None,
            }
        };
        if self.rendered.fetch_add(1, Ordering::Relaxed) == 0 {
            tracing::info!(
                first_output_s = self.started.elapsed().as_secs_f64(),
                "First LFM samples reached native output"
            );
        }
        Some(sample)
    }
}

impl Source for PcmSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> u16 {
        1
    }
    fn sample_rate(&self) -> u32 {
        RATE
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TtsConfig;

    #[tokio::test]
    async fn removed_and_unknown_providers_fail_without_fallback() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (errors, mut seen) = broadcast::channel(16);
        let worker = tokio::spawn(async move { run(&mut rx, &errors).await });
        for (provider, expected) in [("lfm", "lfm-rust"), ("espeak", "Unknown TTS provider")] {
            let config = TtsConfig {
                provider: provider.into(),
                ..Default::default()
            };
            let (done, finished) = tokio::sync::oneshot::channel();
            tx.send(Request::Speak(config, "Hello".into(), Some(done)))
                .unwrap();
            let error = tokio::time::timeout(Duration::from_secs(2), finished)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err();
            assert!(error.contains(expected), "{error}");
            assert!(seen.recv().await.unwrap().contains(expected));
        }
        let (done, finished) = tokio::sync::oneshot::channel();
        tx.send(Request::Shutdown(done)).unwrap();
        tokio::time::timeout(Duration::from_secs(2), finished)
            .await
            .unwrap()
            .unwrap();
        worker.await.unwrap();
    }

    #[test]
    fn source_is_nonblocking_and_stops_even_with_buffered_audio() {
        let (tx, rx) = mpsc::channel(4);
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut source = PcmSource {
            rx,
            cancelled: cancelled.clone(),
            samples: Vec::new().into_iter(),
            rendered: Arc::new(AtomicUsize::new(0)),
            started: Instant::now(),
        };
        assert_eq!(source.next(), Some(0.0));
        tx.try_send(vec![0.5, 0.6]).unwrap();
        assert_eq!(source.next(), Some(0.5));
        cancelled.store(true, Ordering::Relaxed);
        assert_eq!(source.next(), None);
    }
}
